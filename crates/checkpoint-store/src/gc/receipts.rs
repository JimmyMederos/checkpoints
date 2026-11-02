use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{
    iso_ms_utc, parse_plain_json, stringify_plain_json, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir, PublishOptions};
use checkpoint_history::ReachableSet;

use super::plan::{Candidate, CollectionPlan};

pub(crate) const RECEIPT_BUDGET: ByteBudget = ByteBudget::custom("gc-receipt", 64 * 1024 * 1024);

pub(crate) struct PendingRun {
    pub run: String,
    pub decisions: Vec<JsonObject>,
    /// Packs this run meant to replace (`packs.jsonl`): each may be stranded
    /// under `removals/pack-<name>` by a crash.
    pub packs: Vec<String>,
}

fn line(value: JsonValue) -> Result<Vec<u8>, CheckpointError> {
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

/// Append one immutable row: read, extend, durably replace — the same
/// append law `swept.jsonl` has always used (a reader sees the file before
/// or after the row, never a torn middle).
pub(crate) fn append_row(
    authority: &PlatformRootedDir,
    rel: &str,
    row: JsonValue,
) -> Result<(), CheckpointError> {
    let mut bytes = authority
        .read_file_bounded(rel, RECEIPT_BUDGET)?
        .unwrap_or_default();
    bytes.extend(line(row)?);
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
        if entry.kind != EntryKind::Dir {
            continue;
        }
        let run = entry.name.to_str().ok_or_else(|| {
            refusal(
                "gc/bad-run-id",
                "a sweep run id must be a plain identifier, got a non-UTF-8 name",
                JsonObject::from([("run", JsonValue::Null)]),
            )
        })?;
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
                let name = parsed
                    .as_object()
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
                packs.push(name.to_string());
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

fn canonical_rel(kind: &str, id: &str) -> Option<String> {
    match kind {
        "record" => checkpoint_format::RecordId::new(id)
            .ok()
            .map(|id| format!("records/{}/{}.json", id.shard(), id.as_str())),
        "blob" => checkpoint_format::ContentHash::new(id)
            .ok()
            .map(|id| format!("objects/{}/{}", id.shard(), id.as_str())),
        _ => None,
    }
}

/// Put every stranded object of every pending run back at its canonical
/// address before a fresh mark (recovery restores; it never finishes a
/// deletion).
///
/// One run claiming a target twice is unexplained and refuses. Two runs
/// claiming the same target is the ordinary shape of two interrupted runs
/// (H130): the second recovered the first, re-marked, decided to collect
/// the same unreachable object and was killed before it closed the first.
/// Each claim is validated on its own; the target is restored once, and
/// stranded copies that disagree byte for byte refuse.
pub(crate) fn recover_pending_transitions(
    authority: &PlatformRootedDir,
    pending: &[PendingRun],
    now: f64,
) -> Result<Vec<JsonValue>, CheckpointError> {
    // canonical path -> validated stranded bytes, first claim wins
    let mut restore_plan: std::collections::BTreeMap<String, Vec<u8>> = Default::default();
    // canonical pack path -> every stranded copy whose index matches its
    // name, in run order (the body is judged after every run is read)
    let mut pack_candidates: std::collections::BTreeMap<String, Vec<PackCopy>> = Default::default();
    for run in pending {
        let mut expected = std::collections::BTreeSet::new();
        for decision in &run.decisions {
            if decision.get("verdict").and_then(JsonValue::as_str) != Some("collectable") {
                continue;
            }
            let kind = decision
                .get("kind")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    refusal(
                        "gc/cannot-assess",
                        "a collectable GC decision has no string kind",
                        JsonObject::from([("run", JsonValue::from(run.run.as_str()))]),
                    )
                })?;
            let id = decision
                .get("id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    refusal(
                        "gc/cannot-assess",
                        "a collectable GC decision has no string id",
                        JsonObject::from([("run", JsonValue::from(run.run.as_str()))]),
                    )
                })?;
            if canonical_rel(kind, id).is_none() {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a collectable GC decision names an invalid object",
                    JsonObject::from([
                        ("run", JsonValue::from(run.run.as_str())),
                        ("kind", JsonValue::from(kind)),
                        ("id", JsonValue::from(id)),
                    ]),
                ));
            }
            // (kind, id) names exactly one canonical path.
            if !expected.insert(format!("{kind}-{id}")) {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a pending GC run claims the same canonical target more than once",
                    JsonObject::from([
                        ("run", JsonValue::from(run.run.as_str())),
                        ("kind", JsonValue::from(kind)),
                        ("id", JsonValue::from(id)),
                    ]),
                ));
            }
        }
        for name in &run.packs {
            if !expected.insert(format!("pack-{name}")) {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a pending GC run claims the same pack more than once",
                    JsonObject::from([
                        ("run", JsonValue::from(run.run.as_str())),
                        ("pack", JsonValue::from(name.as_str())),
                    ]),
                ));
            }
        }
        let removals_rel = format!("gc/{}/removals", run.run);
        if let Some(entries) = authority.read_dir_bounded(&removals_rel, ByteBudget::DIR_ENTRIES)? {
            for entry in entries {
                let name = entry.name.to_str().ok_or_else(|| {
                    refusal(
                        "gc/cannot-assess",
                        "a pending GC transition has a non-UTF-8 name",
                        JsonObject::from([("run", JsonValue::from(run.run.as_str()))]),
                    )
                })?;
                if entry.kind != EntryKind::File || !expected.contains(name) {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "a pending GC run contains an unexplained removal transition",
                        JsonObject::from([
                            ("run", JsonValue::from(run.run.as_str())),
                            ("name", JsonValue::from(name)),
                            ("kind", JsonValue::from(entry.kind.describe())),
                        ]),
                    ));
                }
            }
        }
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
            let Some(rel) = canonical_rel(kind, id) else {
                continue;
            };
            let staged_rel = transition_rel(&run.run, kind, id);
            let Some(bytes) = authority.read_file_bounded(
                &staged_rel,
                match kind {
                    "record" => checkpoint_fs::ByteBudget::RECORD,
                    "blob" => checkpoint_fs::ByteBudget::FILES_CONTENT,
                    _ => continue,
                },
            )?
            else {
                continue;
            };
            if bytes.is_empty() {
                continue;
            }
            let valid = match kind {
                "blob" => checkpoint_format::sha256_hex(&bytes) == id,
                "record" => std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|text| checkpoint_format::records::decode_record(text).ok())
                    .is_some_and(|record| record.id().as_str() == id),
                _ => false,
            };
            if !valid {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a stranded removal transition does not match its claimed content address",
                    JsonObject::from([
                        ("kind", JsonValue::from(kind)),
                        ("id", JsonValue::from(id)),
                        ("path", JsonValue::from(staged_rel)),
                    ]),
                ));
            }
            crate::seam::pause_point("gc:transition-validated-before-restore");
            match restore_plan.get(&rel) {
                // Another pending run stranded the same object: one restore.
                Some(earlier) if *earlier == bytes => {}
                Some(_) => {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "pending GC runs stranded conflicting bytes for the same canonical target",
                        JsonObject::from([
                            ("run", JsonValue::from(run.run.as_str())),
                            ("path", JsonValue::from(rel.as_str())),
                        ]),
                    ));
                }
                None => {
                    restore_plan.insert(rel, bytes);
                }
            }
        }
        for name in &run.packs {
            let staged_rel = pack_transition_rel(&run.run, name);
            let Some(staged) = authority.open_regular_file(&staged_rel)? else {
                continue;
            };
            let len = staged
                .metadata()
                .map_err(|e| checkpoint_fs::error::io(e, "fstat", &staged_rel))?
                .len();
            if len == 0 {
                // Finished (truncated) transition: nothing to put back.
                continue;
            }
            // A stranded old pack is put back only if it still is exactly
            // the pack it claims to be (its index hashes to its name; its
            // body is checked against that index below).
            let opened = staged
                .try_clone()
                .ok()
                .and_then(|handle| checkpoint_cas::pack::PackFile::open(name.clone(), handle).ok());
            let Some(opened) = opened else {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a stranded removal transition does not match its claimed pack",
                    JsonObject::from([
                        ("pack", JsonValue::from(name.as_str())),
                        ("path", JsonValue::from(staged_rel)),
                    ]),
                ));
            };
            crate::seam::pause_point("gc:transition-validated-before-restore");
            pack_candidates
                .entry(format!("objects/pack/{name}.pack"))
                .or_default()
                .push(PackCopy {
                    run: run.run.clone(),
                    staged_rel,
                    pack: opened,
                });
        }
        if let Some(entries) = authority.read_dir_bounded(&removals_rel, ByteBudget::DIR_ENTRIES)? {
            for entry in entries {
                let name = entry.name.to_str().ok_or_else(|| {
                    refusal(
                        "gc/cannot-assess",
                        "a pending GC transition has a non-UTF-8 name after recovery",
                        JsonObject::from([("run", JsonValue::from(run.run.as_str()))]),
                    )
                })?;
                if entry.kind != EntryKind::File || !expected.contains(name) {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "a pending GC run gained an unexplained removal transition during recovery",
                        JsonObject::from([
                            ("run", JsonValue::from(run.run.as_str())),
                            ("name", JsonValue::from(name)),
                        ]),
                    ));
                }
            }
        }
    }
    // The pack's NAME commits only to its index; the index commits to every
    // entry's content address. A copy is restorable whole only when its
    // body keeps those commitments (each entry header and content hash).
    // Several pending runs may hold a copy of one pack (H130): any copy
    // that verifies is restored (bytes the index does not cover may differ,
    // but every verified copy serves the same verified objects). When none
    // verifies, recovery still never wedges GC: each entry that verifies in
    // SOME copy is salvaged as a loose object, the copies stay where they
    // are, and the objects no copy holds intact are named in a receipt in
    // the claiming run's directory and in the outcome. A target already
    // present needs nothing, so its copies are not judged.
    let mut pack_restore_plan: Vec<(String, PackCopy)> = Vec::new();
    let mut salvage_plan: Vec<PackSalvage> = Vec::new();
    for (rel, candidates) in pack_candidates {
        if authority.metadata(&rel)?.is_some() {
            continue;
        }
        if let Some(at) = candidates
            .iter()
            .position(|copy| pack_body_verifies(&copy.pack))
        {
            let chosen = candidates
                .into_iter()
                .nth(at)
                .expect("position is in range");
            pack_restore_plan.push((rel, chosen));
            continue;
        }
        // The copies share one index (the name is its hash), so the first
        // copy's entries are every copy's entries.
        let mut entries: Vec<checkpoint_cas::pack::IndexEntry> =
            candidates[0].pack.index.entries.clone();
        entries.sort_unstable_by_key(|entry| entry.hash);
        let mut salvage = Vec::new();
        let mut unrecoverable = Vec::new();
        for entry in entries {
            match candidates
                .iter()
                .position(|copy| entry_bytes_verified(&copy.pack, &entry).is_some())
            {
                Some(copy) => salvage.push((copy, entry)),
                None => unrecoverable.push(checkpoint_cas::pack::hex_from_raw(&entry.hash)),
            }
        }
        salvage_plan.push(PackSalvage {
            name: candidates[0].pack.name.clone(),
            copies: candidates,
            salvage,
            unrecoverable,
        });
    }
    crate::seam::pause_point("gc:recovery-preflight-complete-before-publish");
    let mut publish_plan = Vec::new();
    for (rel, bytes) in restore_plan {
        if let Some(existing) = authority.witness_regular_file(&rel)? {
            let matches = existing
                .read_bounded(bytes.len() as u64)
                .is_ok_and(|found| found == bytes);
            if !matches {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a canonical recovery target already exists with conflicting bytes",
                    JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
                ));
            }
        } else {
            publish_plan.push((rel, bytes));
        }
    }
    for (rel, bytes) in publish_plan {
        let (parent, name) = rel.rsplit_once('/').ok_or_else(|| {
            refusal(
                "gc/cannot-assess",
                "a recovery target has no canonical parent",
                JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
            )
        })?;
        authority
            .stage_publication("tmp", "gc-recover", &bytes, PublishOptions::DURABLE)?
            .promote_noreplace(parent, name, PublishOptions::DURABLE)
            .map_err(|error| {
                if is_already_exists_code(error.code) {
                    refusal(
                        "gc/cannot-assess",
                        "the canonical address was recreated during atomic GC recovery",
                        JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
                    )
                } else {
                    error
                }
            })?;
        crate::seam::pause_point("gc:recovery-target-published");
    }
    for (rel, chosen) in pack_restore_plan {
        let staged_rel = chosen.staged_rel;
        let chosen = chosen.pack;
        // A pack's name is the hash of its index: the same name IS the same
        // content set, so an existing target needs nothing.
        if authority.metadata(&rel)?.is_some() {
            continue;
        }
        // Copy from the handle that was verified, never the name again.
        let mut source = &chosen.file;
        std::io::Seek::rewind(&mut source)
            .map_err(|e| checkpoint_fs::error::io(e, "rewind stranded pack", &staged_rel))?;
        let (parent, name) = rel.rsplit_once('/').ok_or_else(|| {
            refusal(
                "gc/cannot-assess",
                "a recovery target has no canonical parent",
                JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
            )
        })?;
        let staged = authority.stage_publication(
            "tmp",
            "gc-recover-pack",
            &[],
            PublishOptions::ATOMIC_ONLY,
        )?;
        let mut sink = staged.file();
        std::io::copy(&mut source, &mut sink)
            .map_err(|e| checkpoint_fs::error::io(e, "copy stranded pack", &staged_rel))?;
        staged.sync_file()?;
        staged
            .promote_noreplace(parent, name, PublishOptions::DURABLE)
            .map_err(|error| {
                if is_already_exists_code(error.code) {
                    refusal(
                        "gc/cannot-assess",
                        "the canonical address was recreated during atomic GC recovery",
                        JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
                    )
                } else {
                    error
                }
            })?;
        crate::seam::pause_point("gc:recovery-target-published");
    }
    let mut salvaged_packs = Vec::new();
    for plan in salvage_plan {
        salvaged_packs.push(salvage_pack(authority, plan, now)?);
    }
    Ok(salvaged_packs)
}

/// One index-valid stranded copy of a pack, from the run that claimed it.
struct PackCopy {
    run: String,
    staged_rel: String,
    pack: checkpoint_cas::pack::PackFile,
}

/// A pack none of whose stranded copies verifies whole: which copy each
/// intact entry is read from, and the entries no copy holds intact.
struct PackSalvage {
    name: String,
    copies: Vec<PackCopy>,
    salvage: Vec<(usize, checkpoint_cas::pack::IndexEntry)>,
    unrecoverable: Vec<String>,
}

/// Publish each intact entry of a damaged stranded pack at its loose
/// address (skipping an address already filled: content-addressed, so the
/// same object), then record what was salvaged and what was not in
/// `gc/<run>/salvage-<pack>.json` of every run that holds a copy. The copies are
/// left untouched. Every step is idempotent, so a crash part-way is
/// finished by the next run.
fn salvage_pack(
    authority: &PlatformRootedDir,
    plan: PackSalvage,
    now: f64,
) -> Result<JsonValue, CheckpointError> {
    let mut salvaged = Vec::new();
    for (copy, entry) in &plan.salvage {
        let id = checkpoint_cas::pack::hex_from_raw(&entry.hash);
        let parent = format!("objects/{}", &id[..2]);
        let rel = format!("{parent}/{id}");
        salvaged.push(JsonValue::from(id.as_str()));
        if authority.metadata(&rel)?.is_some() {
            continue;
        }
        // Read through the handle that was judged, and judged again here.
        let Some(bytes) = entry_bytes_verified(&plan.copies[*copy].pack, entry) else {
            return Err(refusal(
                "gc/cannot-assess",
                "a stranded pack entry changed between its check and its salvage",
                JsonObject::from([
                    ("pack", JsonValue::from(plan.name.as_str())),
                    ("object", JsonValue::from(id.as_str())),
                ]),
            ));
        };
        authority.ensure_dir_all(&parent)?;
        match authority
            .stage_publication("tmp", "gc-salvage", &bytes, PublishOptions::DURABLE)?
            .promote_noreplace(&parent, &id, PublishOptions::DURABLE)
        {
            Ok(_) => {}
            // Filled meanwhile: the address names the content.
            Err(error) if is_already_exists_code(error.code) => {}
            Err(error) => return Err(error),
        }
        crate::seam::pause_point("gc:recovery-target-published");
    }
    let row = JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-pack-salvage")),
        ("run", JsonValue::from(plan.copies[0].run.as_str())),
        ("pack", JsonValue::from(plan.name.as_str())),
        (
            "copies",
            JsonValue::Array(
                plan.copies
                    .iter()
                    .map(|copy| JsonValue::from(copy.staged_rel.as_str()))
                    .collect(),
            ),
        ),
        ("salvaged", JsonValue::Array(salvaged)),
        (
            "unrecoverable",
            JsonValue::Array(
                plan.unrecoverable
                    .iter()
                    .map(|id| JsonValue::from(id.as_str()))
                    .collect(),
            ),
        ),
        ("at", JsonValue::from(iso_ms_utc(now as i64))),
    ]);
    // Every run that holds a copy keeps the receipt, so receipt retention
    // keeps every copy (prune skips a run that holds one), not only the
    // first claiming run's.
    let mut runs: Vec<&str> = plan.copies.iter().map(|copy| copy.run.as_str()).collect();
    runs.sort_unstable();
    runs.dedup();
    for run in runs {
        write_plain(
            authority,
            &format!("gc/{run}/salvage-{}.json", plan.name),
            JsonValue::Object(row.clone()),
        )?;
    }
    Ok(JsonValue::Object(row))
}

/// Does every entry of `pack` keep what its index commits to? Any read
/// failure is "not verified".
fn pack_body_verifies(pack: &checkpoint_cas::pack::PackFile) -> bool {
    let mut entries: Vec<&checkpoint_cas::pack::IndexEntry> = pack.index.entries.iter().collect();
    entries.sort_unstable_by_key(|entry| entry.offset);
    entries
        .into_iter()
        .all(|entry| entry_bytes_verified(pack, entry).is_some())
}

/// The bytes of one entry when it keeps what its index row commits to: the
/// entry header the row implies, and bytes that hash to the entry's address.
fn entry_bytes_verified(
    pack: &checkpoint_cas::pack::PackFile,
    entry: &checkpoint_cas::pack::IndexEntry,
) -> Option<Vec<u8>> {
    let expected = checkpoint_cas::pack::encode_entry_header(&entry.hash, entry.len);
    if pack.read_entry_header(entry).ok()? != expected {
        return None;
    }
    let bytes = pack.read_entry(entry).ok()?;
    (checkpoint_cas::pack::raw_from_hex(&checkpoint_format::sha256_hex(&bytes)) == Some(entry.hash))
        .then_some(bytes)
}

fn is_already_exists_code(code: &str) -> bool {
    matches!(
        code,
        "EEXIST" | "AlreadyExists" | "ERROR_FILE_EXISTS" | "ERROR_ALREADY_EXISTS"
    )
}

fn decision(run: &str, row: &Candidate) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-decision")),
        ("run", JsonValue::from(run)),
        ("kind", JsonValue::from(row.kind.as_str())),
        ("id", JsonValue::from(row.id.as_str())),
        ("bytes", number_u64(row.bytes)),
        ("age_ms", number_f64(row.age_ms)),
        ("verdict", JsonValue::from("collectable")),
        (
            "reason",
            JsonValue::from("unreferenced by any root, and older than the grace window"),
        ),
        ("swept", JsonValue::Bool(false)),
    ]))
}

fn number_u64(value: u64) -> JsonValue {
    if value <= 9_007_199_254_740_991 {
        JsonValue::Int(value as i64)
    } else {
        JsonValue::ApiNumber(checkpoint_format::ApiNumber::finite(value as f64).unwrap())
    }
}

fn number_f64(value: f64) -> JsonValue {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if value.fract() == 0.0 && (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
        JsonValue::Int(value as i64)
    } else {
        JsonValue::ApiNumber(checkpoint_format::ApiNumber::finite(value).unwrap())
    }
}

/// For each pack holding a collectable object, the set of hashes to drop
/// from it (every collectable object loses EVERY copy).
fn pack_drop_sets(
    plan: &CollectionPlan,
) -> std::collections::BTreeMap<usize, std::collections::HashSet<checkpoint_cas::pack::RawHash>> {
    let mut drops: std::collections::BTreeMap<usize, std::collections::HashSet<_>> =
        Default::default();
    for row in &plan.collectable {
        if row.packed.is_empty() {
            continue;
        }
        let Some(raw) = checkpoint_cas::pack::raw_from_hex(&row.id) else {
            continue;
        };
        for &pack in &row.packed {
            drops.entry(pack).or_default().insert(raw);
        }
    }
    drops
}

/// Phase A: durable replacement packs of the survivors, after a durable
/// `packs.jsonl` naming the packs this run will remove (so a crash leaves a
/// recoverable, explained run).
fn rewrite_affected_packs(
    authority: &PlatformRootedDir,
    root: &Path,
    run: &str,
    plan: &CollectionPlan,
    drops: &std::collections::BTreeMap<
        usize,
        std::collections::HashSet<checkpoint_cas::pack::RawHash>,
    >,
) -> Result<(), CheckpointError> {
    if drops.is_empty() {
        return Ok(());
    }
    let mut rows = Vec::new();
    for &pack in drops.keys() {
        rows.push(JsonValue::Object(JsonObject::from([
            ("record_type", JsonValue::from("checkpoint-gc-pack")),
            ("run", JsonValue::from(run)),
            ("pack", JsonValue::from(plan.packs[pack].name.as_str())),
        ])));
    }
    write_rows(authority, &format!("gc/{run}/packs.jsonl"), &rows)?;
    let publisher = crate::publish::Publisher::open(root)?;
    if publisher.rooted().identity() != authority.identity() {
        return Err(refusal(
            "fs/root-identity-changed",
            "the store root changed while GC prepared its pack rewrite",
            JsonObject::from([("path", JsonValue::from(root.display().to_string()))]),
        ));
    }
    for (&pack, drop) in drops {
        authority.revalidate_binding()?;
        let planned = &plan.packs[pack];
        match publisher.rewrite_pack_without(&planned.file, drop)? {
            crate::publish::Rewrite::Corrupt(hash) => {
                return Err(refusal(
                    "gc/cannot-assess",
                    format!(
                        "refusing to rewrite pack {}: surviving object {hash} fails its rehash",
                        planned.name
                    ),
                    JsonObject::from([
                        ("reason", JsonValue::from("pack-entry-corrupt")),
                        ("pack", JsonValue::from(planned.name.as_str())),
                        ("hash", JsonValue::from(hash)),
                        (
                            "recover",
                            JsonValue::from(
                                "run `verify`; repair or remove the damaged object, then re-run",
                            ),
                        ),
                    ]),
                ));
            }
            crate::publish::Rewrite::Replaced | crate::publish::Rewrite::Emptied => {}
        }
    }
    crate::seam::crash_point("gc:pack-replacements-durable-old-present");
    Ok(())
}

/// Phase B: move each old pack to its durable transition name and finish it
/// (truncate). Returns the packs actually removed by this run.
fn remove_old_packs(
    authority: &PlatformRootedDir,
    run: &str,
    plan: &CollectionPlan,
    drops: &std::collections::BTreeMap<
        usize,
        std::collections::HashSet<checkpoint_cas::pack::RawHash>,
    >,
) -> Result<std::collections::HashSet<usize>, CheckpointError> {
    let mut removed = std::collections::HashSet::new();
    for &pack in drops.keys() {
        authority.revalidate_binding()?;
        let planned = &plan.packs[pack];
        let staged_rel = pack_transition_rel(run, &planned.name);
        let Some(staged) =
            authority.stage_witnessed_removal(&planned.rel, &staged_rel, &planned.witness)?
        else {
            continue;
        };
        crate::seam::pause_point("gc:transition-staged-before-unlink");
        crate::seam::crash_point("gc:pack-old-staged-unfinished");
        if let Err(error) = authority.revalidate_binding() {
            authority.restore_staged_removal(&planned.rel, &staged_rel, &staged)?;
            return Err(error);
        }
        authority.finish_staged_removal(&staged)?;
        removed.insert(pack);
        crate::seam::crash_point("gc:pack-old-removed-rows-unwritten");
    }
    Ok(removed)
}

pub(crate) fn sweep(
    authority: &PlatformRootedDir,
    root: &Path,
    run: &str,
    plan: &mut CollectionPlan,
    resurrected: &[JsonValue],
    now: fn() -> f64,
) -> Result<JsonObject, CheckpointError> {
    if !valid_run(run) {
        return Err(refusal(
            "gc/bad-run-id",
            format!("a sweep run id must be a plain identifier, got {run:?}"),
            JsonObject::from([("run", JsonValue::from(run))]),
        ));
    }
    authority.revalidate_binding()?;
    let run_dir = format!("gc/{run}");
    // The run directory may already exist (head closing opens it first), but
    // a run that already wrote its sweep receipts is a reused id.
    for sealed in ["decisions.jsonl", "swept.jsonl", "done.json"] {
        if authority
            .metadata(&format!("{run_dir}/{sealed}"))?
            .is_some()
        {
            return Err(refusal(
                "gc/receipt-run-exists",
                format!("refusing to reuse GC run id {run:?}: {sealed} already exists"),
                JsonObject::from([("run", JsonValue::from(run))]),
            ));
        }
    }
    authority.ensure_dir_all(&run_dir)?;
    authority.ensure_dir_all(&format!("{run_dir}/removals"))?;
    let mut decisions = Vec::new();
    for row in &plan.collectable {
        decisions.extend(line(decision(run, row))?);
    }
    for row in &plan.withheld {
        decisions.extend(line(JsonValue::Object(JsonObject::from([
            ("record_type", JsonValue::from("checkpoint-gc-decision")),
            ("run", JsonValue::from(run)),
            ("kind", JsonValue::from(row.kind.as_str())),
            ("id", JsonValue::from(row.id.as_str())),
            ("bytes", number_u64(row.bytes)),
            ("age_ms", number_f64(row.age_ms)),
            ("verdict", JsonValue::from("withheld")),
            (
                "reason",
                JsonValue::from("unreferenced but inside the grace window; a save in flight is indistinguishable from an abandoned one by reachability alone"),
            ),
            ("swept", JsonValue::Bool(false)),
        ])))?);
    }
    let decisions_rel = format!("{run_dir}/decisions.jsonl");
    authority.durable_write(&decisions_rel, &decisions, PublishOptions::DURABLE)?;
    crate::seam::crash_point("gc:receipts-written-nothing-swept");

    // PACKED objects: replacement packs of the survivors are made durable
    // BEFORE any destructive step (a refusal on a damaged survivor leaves
    // the store as it was, plus harmless duplicate packs); the old packs
    // are removed after the records, below, through the same witnessed,
    // staged, recoverable protocol as loose objects.
    let drops = pack_drop_sets(plan);
    rewrite_affected_packs(authority, root, run, plan, &drops)?;

    let mut ordered: Vec<&Candidate> = plan.collectable.iter().collect();
    ordered.sort_by(|a, b| {
        let rank = |kind| {
            if kind == checkpoint_history::ObjectKind::Record {
                0
            } else {
                1
            }
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.id.encode_utf16().cmp(b.id.encode_utf16()))
    });
    let mut records_remaining = ordered
        .iter()
        .filter(|row| row.kind == checkpoint_history::ObjectKind::Record)
        .count();
    let mut swept_objects = 0_u64;
    let mut swept_bytes = 0.0_f64;
    let mut absent = Vec::new();
    let progress_rel = format!("{run_dir}/swept.jsonl");
    let mut removed_packs: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut packs_removed = false;
    for row in ordered {
        authority.revalidate_binding()?;
        if !packs_removed && row.kind == checkpoint_history::ObjectKind::Blob {
            // Every record is gone; the old packs may go now.
            packs_removed = true;
            removed_packs = remove_old_packs(authority, run, plan, &drops)?;
        }
        let staged_rel = transition_rel(run, row.kind.as_str(), &row.id);
        let mut present = false;
        if let Some(observed) = &row.observed {
            // The descriptor lives only for this one removal.
            let staged = match authority.witness_observed(&row.rel, observed)? {
                Some(witness) => {
                    authority.stage_witnessed_removal(&row.rel, &staged_rel, &witness)?
                }
                None => None,
            };
            present = staged.is_some();
            if let Some(staged) = staged {
                crate::seam::pause_point("gc:transition-staged-before-unlink");
                if let Err(error) = authority.revalidate_binding() {
                    authority.restore_staged_removal(&row.rel, &staged_rel, &staged)?;
                    return Err(error);
                }
                authority.finish_staged_removal(&staged)?;
            }
        }
        present |= row.packed.iter().any(|pack| removed_packs.contains(pack));
        if row.kind == checkpoint_history::ObjectKind::Record {
            records_remaining -= 1;
            if records_remaining == 0 {
                crate::seam::crash_point("gc:records-deleted-blobs-pending");
            }
        }
        crate::seam::crash_point("gc:blob-deleted-index-unwritten");
        if present {
            swept_objects += 1;
            swept_bytes += row.bytes as f64;
        } else {
            absent.push(JsonValue::Object(JsonObject::from([
                ("kind", JsonValue::from(row.kind.as_str())),
                ("id", JsonValue::from(row.id.as_str())),
            ])));
        }
        let progress = JsonValue::Object(JsonObject::from([
            ("record_type", JsonValue::from("checkpoint-gc-swept")),
            ("run", JsonValue::from(run)),
            ("kind", JsonValue::from(row.kind.as_str())),
            ("id", JsonValue::from(row.id.as_str())),
            ("bytes", number_u64(row.bytes)),
            ("present", JsonValue::Bool(present)),
            ("at", JsonValue::from(iso_ms_utc(now() as i64))),
        ]));
        append_row(authority, &progress_rel, progress)?;
    }
    crate::seam::crash_point("gc:sweep-done-run-unclosed");
    plan.swept = true;
    let outcome = JsonObject::from([
        ("run", JsonValue::from(run)),
        ("armed", JsonValue::Bool(true)),
        ("swept", JsonValue::Bool(true)),
        ("swept_objects", number_u64(swept_objects)),
        ("swept_bytes", number_f64(swept_bytes)),
        ("already_absent", JsonValue::Array(absent)),
        (
            "receipts",
            JsonValue::from(root.join(&decisions_rel).to_string_lossy().as_ref()),
        ),
        (
            "announced_objects",
            number_u64(plan.collectable.len() as u64),
        ),
        ("announced_bytes", number_f64(plan.collectable_bytes)),
        ("resurrected", JsonValue::Array(resurrected.to_vec())),
    ]);
    let mut done = JsonObject::from([("record_type", JsonValue::from("checkpoint-gc-run"))]);
    for (key, value) in outcome.iter() {
        done.set(key, value.clone());
    }
    done.set("finished_at", JsonValue::from(iso_ms_utc(now() as i64)));
    write_plain(
        authority,
        &format!("{run_dir}/done.json"),
        JsonValue::Object(done),
    )?;
    Ok(outcome)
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
        let _ = std::fs::remove_dir_all(root);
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
}
