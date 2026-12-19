#[cfg(test)]
use super::plan::CollectionPlan;
use checkpoint_format::error::refusal;
use checkpoint_format::{
    iso_ms_utc, parse_plain_json, stringify_plain_json, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir, PublishOptions};
use checkpoint_history::ReachableSet;

mod recovery;
mod sweep;
#[cfg(test)]
use recovery::is_already_exists_code;
pub(crate) use recovery::recover_pending_transitions;
pub(crate) use sweep::sweep;

pub(crate) const RECEIPT_BUDGET: ByteBudget = ByteBudget::custom("gc-receipt", 64 * 1024 * 1024);

pub(crate) struct PendingPack {
    pub name: String,
    /// Blob hashes this run planned to drop from `name` (empty on legacy
    /// `packs.jsonl` rows that did not carry `dropped`).
    pub dropped: Vec<String>,
}

pub(crate) struct PendingRun {
    pub run: String,
    pub decisions: Vec<JsonObject>,
    /// Packs this run meant to replace (`packs.jsonl`): each may be stranded
    /// under `removals/pack-<name>` by a crash.
    pub packs: Vec<PendingPack>,
}

pub(super) fn line(value: JsonValue) -> Result<Vec<u8>, CheckpointError> {
    let mut bytes = stringify_plain_json(&value)?.into_bytes();
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_plain(
    authority: &PlatformRootedDir,
    rel: &str,
    value: JsonValue,
) -> Result<(), CheckpointError> {
    authority.durable_write(rel, &line(value)?, PublishOptions::DURABLE)?;
    Ok(())
}

pub(crate) fn valid_run(run: &str) -> bool {
    !run.is_empty()
        && run
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// Replace `rel` with exactly `rows` (one durable write).
pub(crate) fn write_rows(
    authority: &PlatformRootedDir,
    rel: &str,
    rows: &[JsonValue],
) -> Result<(), CheckpointError> {
    let mut bytes = Vec::new();
    for row in rows {
        bytes.extend(line(row.clone())?);
    }
    authority.durable_write(rel, &bytes, PublishOptions::DURABLE)?;
    Ok(())
}

/// Batched durability thresholds for append-only `swept.jsonl` writes.
/// Each row is written immediately to the `O_APPEND` handle (never held in a
/// userspace buffer across crash seams); `fsync` is amortized across batches
/// and always runs before the sweep seals `done.json`.
pub(super) const SWEPT_SYNC_BATCH_ROWS: usize = 128;
pub(super) const SWEPT_SYNC_BATCH_BYTES: usize = 64 * 1024;

/// Append-only writer for `gc/<run>/swept.jsonl`: lazily creates the file
/// exclusively with `O_APPEND` on the first row, writes each row directly
/// without re-reading or replacing the file, and batches `fsync`s with a
/// single parent-directory sync on first durability barrier and on finish.
pub(super) struct SweptLog<'a> {
    authority: &'a PlatformRootedDir,
    run_dir: String,
    rel: String,
    file: Option<std::fs::File>,
    dir_synced: bool,
    unsynced_rows: usize,
    unsynced_bytes: usize,
    written_bytes: u64,
}

impl<'a> SweptLog<'a> {
    pub(super) fn new(authority: &'a PlatformRootedDir, run_dir: &str) -> Self {
        Self {
            authority,
            run_dir: run_dir.to_string(),
            rel: format!("{run_dir}/swept.jsonl"),
            file: None,
            dir_synced: false,
            unsynced_rows: 0,
            unsynced_bytes: 0,
            written_bytes: 0,
        }
    }

    pub(super) fn append(&mut self, row: JsonValue) -> Result<(), CheckpointError> {
        use std::io::Write;
        let bytes = line(row)?;
        let written_bytes = self.written_bytes.saturating_add(bytes.len() as u64);
        if written_bytes > RECEIPT_BUDGET.bytes {
            return Err(refusal(
                "gc/cannot-assess",
                "the swept receipt would exceed its read budget",
                JsonObject::from([("reason", JsonValue::from("receipt-budget"))]),
            ));
        }
        if self.file.is_none() {
            self.file = Some(self.authority.create_append_file(&self.rel)?);
        }
        self.file
            .as_mut()
            .expect("opened above")
            .write_all(&bytes)
            .map_err(|e| checkpoint_fs::error::io(e, "append swept receipt", &self.rel))?;
        self.written_bytes = written_bytes;
        self.unsynced_rows += 1;
        self.unsynced_bytes += bytes.len();
        if self.unsynced_rows >= SWEPT_SYNC_BATCH_ROWS
            || self.unsynced_bytes >= SWEPT_SYNC_BATCH_BYTES
        {
            self.sync()?;
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), CheckpointError> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        if self.unsynced_rows == 0 && self.dir_synced {
            return Ok(());
        }
        checkpoint_fs::barriers::file();
        file.sync_all()
            .map_err(|e| checkpoint_fs::error::io(e, "sync swept receipt", &self.rel))?;
        if !self.dir_synced {
            // `false`: the platform did not flush it. It is asked again at
            // the next barrier, never recorded as done.
            self.dir_synced = self.authority.sync_directory(&self.run_dir)?;
        }
        self.unsynced_rows = 0;
        self.unsynced_bytes = 0;
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<(), CheckpointError> {
        self.sync()
    }
}

/// Decoded rows of an append-only `swept.jsonl` file.
#[derive(Debug)]
pub(crate) struct SweptRows {
    pub rows: Vec<JsonObject>,
    /// Raw intact lines (without trailing `\n`), in order.
    pub intact_lines: Vec<String>,
    /// Whether at least one invalid line was dropped.
    pub dropped_invalid: bool,
}

/// Parse `swept.jsonl` bytes: tolerates a torn FINAL non-empty line (a crash
/// mid-append can cut the last line, even mid-codepoint), while refusing any
/// invalid INTERIOR line.
pub(crate) fn parse_swept_rows(bytes: &[u8], rel: &str) -> Result<SweptRows, CheckpointError> {
    parse_swept_rows_from(bytes, rel, false)
}

/// [`parse_swept_rows`] for a pending run (no `done.json`). A power loss can
/// leave zero-filled gaps in unsynced append data. Keep every complete row
/// across those gaps so recovery only has to reconstruct missing rows from
/// the decision receipts and removal markers. Finished runs stay strict.
pub(crate) fn parse_pending_swept_rows(
    bytes: &[u8],
    rel: &str,
) -> Result<SweptRows, CheckpointError> {
    parse_swept_rows_from(bytes, rel, true)
}

fn parse_swept_rows_from(
    bytes: &[u8],
    rel: &str,
    pending: bool,
) -> Result<SweptRows, CheckpointError> {
    let non_empty: Vec<&[u8]> = bytes
        .split(|&byte| byte == b'\n')
        .filter(|slice| !slice.iter().all(u8::is_ascii_whitespace))
        .collect();
    let mut rows = Vec::with_capacity(non_empty.len());
    let mut intact_lines = Vec::with_capacity(non_empty.len());
    let mut dropped_invalid = false;
    for (index, raw) in non_empty.iter().enumerate() {
        let can_drop = pending || index + 1 == non_empty.len();
        let text = match std::str::from_utf8(raw) {
            Ok(text) => text.trim_end_matches('\r'),
            Err(_) if can_drop => {
                dropped_invalid = true;
                continue;
            }
            Err(_) => {
                return Err(refusal(
                    "json/invalid-utf8",
                    "input is not valid UTF-8",
                    JsonObject::from([("path", JsonValue::from(rel))]),
                ));
            }
        };
        let parsed = match parse_plain_json(text) {
            Ok(parsed) => parsed,
            Err(_) if can_drop => {
                dropped_invalid = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        let Some(object) = parsed.into_object() else {
            if can_drop {
                dropped_invalid = true;
                continue;
            }
            return Err(refusal(
                "json/bad-shape",
                "a GC swept receipt row must be an object",
                JsonObject::from([("path", JsonValue::from(rel))]),
            ));
        };
        rows.push(object);
        intact_lines.push(text.to_string());
    }
    Ok(SweptRows {
        rows,
        intact_lines,
        dropped_invalid,
    })
}

/// Append one immutable row to a small, low-frequency receipt file
/// (`heads.jsonl`, `receipt-overflow.jsonl`) by reading, extending, and
/// durably replacing. High-volume `swept.jsonl` writes use [`SweptLog`]
/// (`O_APPEND` with batched fsyncs) instead.
pub(crate) fn append_row(
    authority: &PlatformRootedDir,
    rel: &str,
    row: JsonValue,
) -> Result<(), CheckpointError> {
    let mut bytes = authority
        .read_file_bounded(rel, RECEIPT_BUDGET)?
        .unwrap_or_default();
    let row = line(row)?;
    let next = (bytes.len() as u64).saturating_add(row.len() as u64);
    if next > RECEIPT_BUDGET.bytes {
        return Err(checkpoint_fs::error::budget_exceeded(
            rel,
            RECEIPT_BUDGET.role,
            next,
            RECEIPT_BUDGET.bytes,
        ));
    }
    bytes.extend(row);
    authority.durable_write(rel, &bytes, PublishOptions::DURABLE)?;
    Ok(())
}

/// A run id is minted once and never reused: refuse (before any effect)
/// when its directory already exists.
pub(crate) fn assert_run_free(
    authority: &PlatformRootedDir,
    run: &str,
) -> Result<(), CheckpointError> {
    if !valid_run(run) {
        return Err(refusal(
            "gc/bad-run-id",
            format!("a sweep run id must be a plain identifier, got {run:?}"),
            JsonObject::from([("run", JsonValue::from(run))]),
        ));
    }
    if authority.metadata(&format!("gc/{run}"))?.is_some() {
        return Err(refusal(
            "gc/receipt-run-exists",
            format!("refusing to reuse GC run id {run:?}: its receipt directory already exists"),
            JsonObject::from([("run", JsonValue::from(run))]),
        ));
    }
    Ok(())
}

pub(super) fn ensure_run_dir(
    authority: &PlatformRootedDir,
    run_dir: &str,
) -> Result<(), CheckpointError> {
    authority.ensure_dir_all(run_dir)?;
    #[cfg(unix)]
    sync_receipt_parents(authority)?;
    Ok(())
}

/// Make runs discoverable after a crash. A previous attempt may have left
/// either the run or gc/ itself visible before its entry reached disk.
#[cfg(unix)]
pub(super) fn sync_receipt_parents(authority: &PlatformRootedDir) -> Result<(), CheckpointError> {
    authority.sync_directory("gc")?;
    authority.sync_directory("")?;
    Ok(())
}

pub(crate) fn new_run_id(now: f64) -> Result<String, CheckpointError> {
    let bytes = crate::rand::random_bytes(4)?;
    let suffix: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let digits: String = iso_ms_utc(now as i64)
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    Ok(format!("gc-{digits}-{suffix}"))
}

pub(crate) fn pending_runs(
    authority: &PlatformRootedDir,
) -> Result<Vec<PendingRun>, CheckpointError> {
    authority.revalidate_binding()?;
    let Some(mut entries) = authority.read_dir_bounded("gc", ByteBudget::DIR_ENTRIES)? else {
        return Ok(Vec::new());
    };
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut pending = Vec::new();
    for entry in entries {
        if !matches!(entry.kind, EntryKind::Dir | EntryKind::Unknown) {
            continue;
        }
        let run = entry.name.to_str().ok_or_else(|| {
            refusal(
                "gc/bad-run-id",
                "a sweep run id must be a plain identifier, got a non-UTF-8 name",
                JsonObject::from([("run", JsonValue::Null)]),
            )
        })?;
        if entry.kind == EntryKind::Unknown {
            match authority.metadata(&format!("gc/{run}"))? {
                Some(meta) if meta.kind == EntryKind::Dir => {}
                Some(_) | None => continue,
            }
        }
        if !valid_run(run) {
            return Err(refusal(
                "gc/bad-run-id",
                format!("a sweep run id must be a plain identifier, got {run:?}"),
                JsonObject::from([("run", JsonValue::from(run))]),
            ));
        }
        let done = format!("gc/{run}/done.json");
        if authority
            .read_file_bounded(&done, RECEIPT_BUDGET)?
            .is_some()
        {
            continue;
        }
        let decisions_rel = format!("gc/{run}/decisions.jsonl");
        let mut decisions = Vec::new();
        if let Some(bytes) = authority.read_file_bounded(&decisions_rel, RECEIPT_BUDGET)? {
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                refusal(
                    "json/invalid-utf8",
                    "input is not valid UTF-8",
                    JsonObject::from([("path", JsonValue::from(decisions_rel.as_str()))]),
                )
            })?;
            for raw in text.lines().filter(|line| !line.trim().is_empty()) {
                let parsed = parse_plain_json(raw)?;
                let object = parsed.as_object().ok_or_else(|| {
                    refusal(
                        "json/bad-shape",
                        "a GC decision receipt row must be an object",
                        JsonObject::from([("path", JsonValue::from(decisions_rel.as_str()))]),
                    )
                })?;
                decisions.push(object.clone());
            }
        }
        let packs_rel = format!("gc/{run}/packs.jsonl");
        let mut packs = Vec::new();
        if let Some(bytes) = authority.read_file_bounded(&packs_rel, RECEIPT_BUDGET)? {
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                refusal(
                    "json/invalid-utf8",
                    "input is not valid UTF-8",
                    JsonObject::from([("path", JsonValue::from(packs_rel.as_str()))]),
                )
            })?;
            for raw in text.lines().filter(|line| !line.trim().is_empty()) {
                let parsed = parse_plain_json(raw)?;
                let object = parsed.as_object();
                let name = object
                    .and_then(|row| row.get("pack"))
                    .and_then(JsonValue::as_str)
                    .filter(|name| checkpoint_cas::pack::raw_from_hex(name).is_some())
                    .ok_or_else(|| {
                        refusal(
                            "gc/cannot-assess",
                            "a GC pack row does not name a pack",
                            JsonObject::from([("path", JsonValue::from(packs_rel.as_str()))]),
                        )
                    })?;
                let mut dropped = Vec::new();
                if let Some(raw_dropped) = object.and_then(|row| row.get("dropped")) {
                    let items = raw_dropped.as_array().ok_or_else(|| {
                        refusal(
                            "gc/cannot-assess",
                            "a GC pack row has a non-array dropped list",
                            JsonObject::from([("path", JsonValue::from(packs_rel.as_str()))]),
                        )
                    })?;
                    for item in items {
                        let hash = item
                            .as_str()
                            .filter(|h| checkpoint_cas::pack::raw_from_hex(h).is_some())
                            .ok_or_else(|| {
                                refusal(
                                    "gc/cannot-assess",
                                    "a GC pack row dropped list contains an invalid blob hash",
                                    JsonObject::from([(
                                        "path",
                                        JsonValue::from(packs_rel.as_str()),
                                    )]),
                                )
                            })?;
                        dropped.push(hash.to_string());
                    }
                }
                packs.push(PendingPack {
                    name: name.to_string(),
                    dropped,
                });
            }
        }
        pending.push(PendingRun {
            run: run.to_string(),
            decisions,
            packs,
        });
    }
    Ok(pending)
}

pub(crate) fn resurrected(pending: &[PendingRun], marked: &ReachableSet) -> Vec<JsonValue> {
    let mut rows = Vec::new();
    for run in pending {
        for decision in &run.decisions {
            if decision.get("verdict").and_then(JsonValue::as_str) != Some("collectable") {
                continue;
            }
            let Some(kind) = decision.get("kind").and_then(JsonValue::as_str) else {
                continue;
            };
            let Some(id) = decision.get("id").and_then(JsonValue::as_str) else {
                continue;
            };
            if !marked
                .objects
                .iter()
                .any(|row| row.kind.as_str() == kind && row.id == id)
            {
                continue;
            }
            let mut row = JsonObject::from([
                ("run", JsonValue::from(run.run.as_str())),
                ("kind", JsonValue::from(kind)),
                ("id", JsonValue::from(id)),
            ]);
            if let Some(bytes) = decision.get("bytes") {
                row.set("bytes", bytes.clone());
            }
            rows.push(JsonValue::Object(row));
        }
    }
    rows
}

fn transition_rel(run: &str, kind: &str, id: &str) -> String {
    format!("gc/{run}/removals/{kind}-{id}")
}

fn pack_transition_rel(run: &str, name: &str) -> String {
    format!("gc/{run}/removals/pack-{name}")
}

pub(crate) fn close_pending(
    authority: &PlatformRootedDir,
    pending: &PendingRun,
    superseded_by: &str,
    now: f64,
) -> Result<(), CheckpointError> {
    authority.revalidate_binding()?;
    write_plain(
        authority,
        &format!("gc/{}/done.json", pending.run),
        JsonValue::Object(JsonObject::from([
            ("record_type", JsonValue::from("checkpoint-gc-run")),
            ("run", JsonValue::from(pending.run.as_str())),
            ("armed", JsonValue::Null),
            ("swept", JsonValue::Bool(false)),
            ("superseded_by", JsonValue::from(superseded_by)),
            (
                "why",
                JsonValue::from("interrupted; its pending list was re-marked rather than replayed"),
            ),
            ("finished_at", JsonValue::from(iso_ms_utc(now as i64))),
        ])),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn swept_append_accepts_the_exact_cap_and_rejects_the_next_row() {
        use super::{line, SweptLog, RECEIPT_BUDGET};
        use checkpoint_format::JsonValue;
        use checkpoint_fs::PlatformRootedDir;

        let root = std::env::temp_dir().join(format!("ckpt-swept-cap-{}", std::process::id()));
        let root = checkpoint_testdir::TestDir::adopt(root);
        std::fs::create_dir_all(root.join("run")).unwrap();
        let authority = PlatformRootedDir::open(&root).unwrap();
        let mut log = SweptLog::new(&authority, "run");
        let row = JsonValue::Object(checkpoint_format::JsonObject::from([
            ("kind", JsonValue::from("blob")),
            ("id", JsonValue::from("address")),
            ("present", JsonValue::Bool(true)),
        ]));
        let encoded = line(row.clone()).unwrap();
        // Account for earlier rows without writing 64 MiB in a unit test.
        log.written_bytes = RECEIPT_BUDGET.bytes - encoded.len() as u64;
        log.append(row.clone()).unwrap();
        assert_eq!(log.written_bytes, RECEIPT_BUDGET.bytes);
        let error = log.append(row).unwrap_err();
        assert_eq!(error.code, "gc/cannot-assess");
        assert_eq!(
            error.detail.get("reason"),
            Some(&JsonValue::from("receipt-budget"))
        );
        log.finish().unwrap();
        assert_eq!(
            std::fs::read(root.join("run").join("swept.jsonl")).unwrap(),
            encoded
        );
    }

    /// A directory flush the platform did not do (here: the user may not add
    /// files to the held directory, which NTFS needs of a flush) is not
    /// recorded as done; the next barrier asks again. It used to be recorded
    /// whatever the answer.
    #[cfg(windows)]
    #[test]
    fn a_directory_that_was_not_flushed_is_not_recorded_as_flushed() {
        use super::SweptLog;
        use checkpoint_format::{JsonObject, JsonValue};
        use checkpoint_fs::PlatformRootedDir;

        let root = std::env::temp_dir().join(format!("ckpt-swept-sync-{}", std::process::id()));
        let root = checkpoint_testdir::TestDir::adopt(root);
        std::fs::create_dir_all(&root).unwrap();
        let icacls = |args: &[&str]| {
            let out = std::process::Command::new("icacls")
                .arg(root.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        // The held directory itself is the run's: one below it would be
        // refused at its open, before any flush.
        let authority = PlatformRootedDir::open(&root).unwrap();
        let mut log = SweptLog::new(&authority, "");
        log.file = Some(std::fs::File::create(root.join("swept.jsonl")).unwrap());
        let row = JsonValue::Object(JsonObject::from([("kind", JsonValue::from("blob"))]));
        log.append(row).unwrap();
        // Everyone, add-file, on this folder only.
        icacls(&["/deny", "*S-1-1-0:(WD)"]);
        let denied = log.sync();
        let recorded = log.dir_synced;
        icacls(&["/remove:d", "*S-1-1-0"]);
        denied.unwrap();
        assert!(!recorded, "a flush that was denied was recorded as done");
        log.sync().unwrap();
        assert!(log.dir_synced);
        log.finish().unwrap();
    }

    #[test]
    fn a_run_id_is_never_reused() {
        let root = std::env::temp_dir().join(format!(
            "gc-run-reuse-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = checkpoint_testdir::TestDir::adopt(root);
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(root.join("gc/gc_taken")).unwrap();
        let authority = checkpoint_fs::PlatformRootedDir::open(&root).unwrap();
        super::assert_run_free(&authority, "gc_fresh").unwrap();
        let err = super::assert_run_free(&authority, "gc_taken").unwrap_err();
        assert_eq!(err.code, "gc/receipt-run-exists");
        assert_eq!(
            err.detail.get("run"),
            Some(&checkpoint_format::JsonValue::from("gc_taken"))
        );
        // The sweep itself refuses a run whose receipts are already sealed,
        // even when the directory was opened by head closing first.
        std::fs::write(root.join("gc/gc_taken/decisions.jsonl"), b"").unwrap();
        let mut plan = super::CollectionPlan {
            collectable: Vec::new(),
            collectable_bytes: 0.0,
            withheld: Vec::new(),
            withheld_bytes: 0.0,
            kept_bytes: 0.0,
            kept_objects: 0,
            missing: Vec::new(),
            roots: Vec::new(),
            records_walked: 0,
            grace_ms: 0.0,
            journal: checkpoint_format::JsonObject::new(),
            swept: false,
            packs: Vec::new(),
        };
        let err = super::sweep(&authority, &root, "gc_taken", &mut plan, &[], || 0.0).unwrap_err();
        assert_eq!(err.code, "gc/receipt-run-exists");
    }

    #[test]
    fn platform_no_replace_conflicts_share_one_gc_classification() {
        for code in [
            "EEXIST",
            "AlreadyExists",
            "ERROR_FILE_EXISTS",
            "ERROR_ALREADY_EXISTS",
        ] {
            assert!(super::is_already_exists_code(code));
        }
        assert!(!super::is_already_exists_code("EPERM"));
    }

    #[test]
    fn swept_log_appends_in_place_without_rewriting_and_batches_syncs() {
        let root = std::env::temp_dir().join(format!(
            "gc-swept-append-{}-{}-{}",
            std::process::id(),
            {
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = checkpoint_testdir::TestDir::adopt(root);
        let run = "gc-append-test";
        let run_dir = root.join("gc").join(run);
        std::fs::create_dir_all(&run_dir).unwrap();
        let authority = checkpoint_fs::PlatformRootedDir::open(&root).unwrap();

        let total = super::SWEPT_SYNC_BATCH_ROWS + 25;
        let mut log = super::SweptLog::new(&authority, &format!("gc/{run}"));
        let swept_path = run_dir.join("swept.jsonl");
        assert!(!swept_path.exists(), "swept.jsonl is created lazily");

        let mut initial_id = None;
        for index in 0..total {
            let id = format!("{index:064x}");
            let row = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
                (
                    "record_type",
                    checkpoint_format::JsonValue::from("checkpoint-gc-swept"),
                ),
                ("run", checkpoint_format::JsonValue::from(run)),
                ("kind", checkpoint_format::JsonValue::from("blob")),
                ("id", checkpoint_format::JsonValue::from(id.as_str())),
                ("bytes", checkpoint_format::JsonValue::Int(42)),
                ("present", checkpoint_format::JsonValue::Bool(true)),
                (
                    "at",
                    checkpoint_format::JsonValue::from("2026-01-01T00:00:00.000Z"),
                ),
            ]));
            log.append(row).unwrap();
            if index == 0 || index == 10 || index == super::SWEPT_SYNC_BATCH_ROWS {
                let file = std::fs::File::open(&swept_path).unwrap();
                let current_id = checkpoint_fs::backend::file_id(&file).unwrap();
                match initial_id {
                    None => initial_id = Some(current_id),
                    Some(expected) => assert_eq!(
                        current_id, expected,
                        "swept.jsonl inode must stay unchanged (append, not rewrite) at row {index}"
                    ),
                }
            }
        }
        log.finish().unwrap();

        let final_file = std::fs::File::open(&swept_path).unwrap();
        assert_eq!(
            checkpoint_fs::backend::file_id(&final_file).unwrap(),
            initial_id.unwrap()
        );
        let entries: Vec<_> = std::fs::read_dir(&run_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["swept.jsonl".to_string()]);

        let bytes = std::fs::read(&swept_path).unwrap();
        let parsed = super::parse_swept_rows(&bytes, "gc/gc-append-test/swept.jsonl").unwrap();
        assert!(!parsed.dropped_invalid);
        assert_eq!(parsed.rows.len(), total);

        // Existing reader in checkpoint-integrity reads the appended file cleanly.
        let fs = checkpoint_integrity::receipts::StoreFs::open(&root);
        let last_id = format!("{:064x}", total - 1);
        let gone =
            checkpoint_integrity::receipts::explain_missing_object(&fs, &root, "blob", &last_id);
        assert_eq!(gone.state, checkpoint_integrity::receipts::GONE_RETIRED);
        assert_eq!(gone.run.as_deref(), Some(run));
    }

    #[test]
    fn parse_swept_rows_tolerates_torn_final_line_and_refuses_interior_tear() {
        let rel = "gc/r/swept.jsonl";
        // Truncated JSON final line.
        let torn_json = b"{\"kind\":\"blob\",\"id\":\"a\",\"present\":true}\n{\"kind\":\"bl";
        let parsed = super::parse_swept_rows(torn_json, rel).unwrap();
        assert!(parsed.dropped_invalid);
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.intact_lines.len(), 1);

        // Split UTF-8 final line.
        let torn_utf8 = b"{\"kind\":\"blob\",\"id\":\"a\",\"present\":true}\n\xe2\x98";
        let parsed = super::parse_swept_rows(torn_utf8, rel).unwrap();
        assert!(parsed.dropped_invalid);
        assert_eq!(parsed.rows.len(), 1);

        // Interior malformed JSON must refuse.
        let interior_json = b"{\"bad\n{\"kind\":\"blob\",\"id\":\"a\",\"present\":true}\n";
        assert!(super::parse_swept_rows(interior_json, rel).is_err());

        // A pending run keeps complete rows on both sides of a gap.
        let gap = b"{\"kind\":\"blob\",\"id\":\"a\",\"present\":true}\n\0\0\0\n{\"kind\":\"blob\",\"id\":\"b\",\"present\":true}\n";
        assert!(super::parse_swept_rows(gap, rel).is_err());
        let pending = super::parse_pending_swept_rows(gap, rel).unwrap();
        assert!(pending.dropped_invalid);
        assert_eq!(pending.intact_lines.len(), 2);
        assert!(pending.intact_lines[0].contains("\"a\""));
        assert!(pending.intact_lines[1].contains("\"b\""));

        // Interior invalid UTF-8 must refuse.
        let interior_utf8 = b"\xff\n{\"kind\":\"blob\",\"id\":\"a\",\"present\":true}\n";
        assert_eq!(
            super::parse_swept_rows(interior_utf8, rel)
                .unwrap_err()
                .code,
            "json/invalid-utf8"
        );

        // Interior non-object JSON must refuse.
        let interior_shape = b"123\n{\"kind\":\"blob\",\"id\":\"a\",\"present\":true}\n";
        assert_eq!(
            super::parse_swept_rows(interior_shape, rel)
                .unwrap_err()
                .code,
            "json/bad-shape"
        );
    }
}
