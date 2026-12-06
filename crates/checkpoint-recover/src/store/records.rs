//! Record verification, resilient `--list` scanning, and direct/prefix `--ref`
//! resolution for [`StoreRoot`].
//!
//! Every record that is listed as healthy or chosen by `--ref` passes the same
//! verification gate:
//!
//! 1. strict restricted-value-model JSON parse (`parse_json_bytes`),
//! 2. supported schema major (`assert_supported_schema`, major 1),
//! 3. both content and integrity hashes (`verify_record`), and
//! 4. filename binding (`verified_id == filename stem`, else `record/misfiled`).
//!
//! A cryptographically valid record whose filename matches its verified id but
//! sits in the wrong 2-hex shard directory stays recoverable: it is returned
//! (and listed as healthy, exit 0) with a stderr warning naming both the actual
//! and expected shards.
//!
//! Full 64-lowercase-hex `--ref` ids read `records/<id[..2]>/<id>.json`
//! directly without scanning `records/`, falling back to probing `<id>.json` in
//! other 2-hex shards only after a miss. Prefixes check matching shard(s)
//! first, refusing if any matching shard directory cannot be read (so an
//! unreadable shard cannot hide an ambiguous match), skipping non-directory
//! 2-hex entries (`fs/type-mismatch`) with a note, and falling back to other
//! shards only when the matching shard(s) held no candidates.

use checkpoint_format::records::{assert_supported_schema, verify_record};
use checkpoint_format::{parse_json_bytes, CheckpointError, ErrorKind, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind};

use super::{
    absent_member_error, cannot_read_records, fs_read_error, is_hex_address, is_hex_shard,
    js_display, require_address, row_from_object, DamagedRecord, RecordListing, RecordRow,
    ResolvedRecord, SkippedCollector, StoreRoot, WalkTracker,
};
use crate::{slice12, RecoverError};

/// Parse and authenticate one record file's bytes against the 64-hex filename
/// it was read from. Wrong-shard placement is NOT a refusal here: callers emit
/// a warning when `shard != &verified_id[..2]` and still recover the record.
pub(super) fn parse_and_verify_record(
    filed_id: &str,
    bytes: &[u8],
) -> Result<RecordRow, RecoverError> {
    let value = parse_json_bytes(bytes).map_err(|err| RecoverError::new(err.to_string()))?;
    assert_supported_schema(&value).map_err(|err| RecoverError::new(err.to_string()))?;
    let JsonValue::Object(object) = value else {
        return Err(RecoverError::new(
            "record/unknown-schema-major: checkpoint record is not a JSON object",
        ));
    };
    verify_record(&object).map_err(|err| RecoverError::new(err.to_string()))?;
    let verified_id = object
        .get("id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| RecoverError::new("record/id-mismatch: verified record has no string id"))?;
    if verified_id != filed_id {
        return Err(RecoverError::new(format!(
            "record/misfiled: the file for checkpoint {filed_id} holds checkpoint {verified_id}"
        )));
    }
    Ok(row_from_object(verified_id, &object))
}

fn wrong_shard_warning(id: &str, actual_shard: &str, rel_path: &str) -> String {
    format!(
        "warning: {} ({rel_path}): filed in shard {actual_shard:?}, expected {:?}",
        slice12(id),
        &id[..2]
    )
}

/// One 64-hex record filename matched during a prefix scan.
struct Candidate {
    shard: String,
    id: String,
    rel: String,
    display: String,
}

impl StoreRoot {
    /// True when a 2-hex shard entry failed `fs/type-mismatch` specifically
    /// because it is a plain non-directory (regular or special file), NOT a
    /// symlink. Verified via no-follow `metadata` (`lstat`) because Linux
    /// `openat(O_DIRECTORY | O_NOFOLLOW)` reports `ENOTDIR` for symlinks too.
    fn is_non_symlink_non_dir(&self, shard_rel: &str, err: &CheckpointError) -> bool {
        if err.code != "fs/type-mismatch" {
            return false;
        }
        matches!(
            self.root.metadata(shard_rel),
            Ok(Some(meta)) if matches!(meta.kind, EntryKind::File | EntryKind::Other)
        )
    }

    /// Confirm `<store>/records` exists and is a readable real directory.
    /// Used when a narrowed lookup observes absence (`Ok(None)`) or a non-hex
    /// ref so an absent, unreadable, or symlinked `records/` reports its own
    /// error rather than `no record matching <ref>`.
    fn ensure_records_dir_exists(&self) -> Result<(), RecoverError> {
        let records_dir = format!("{}/records", self.display.display());
        let walk_root = self
            .root
            .walk_root()
            .map_err(|err| cannot_read_records(&self.display, &err))?;
        match self.root.walk_open_dir(&walk_root, "records", "records") {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(absent_member_error("scandir", &records_dir)),
            Err(err) if err.kind == ErrorKind::Io => Err(cannot_read_records(&self.display, &err)),
            Err(err) => Err(fs_read_error(&err, "scandir", &records_dir)),
        }
    }

    /// Resilient `<store>/records` walk used by `--list`:
    ///
    /// - Missing, unreadable, or non-directory `records/`, and any traversal
    ///   budget exhaustion (`dir-entries`, `walk-*`), fail fatally (`Err`).
    /// - Stray non-shard entries at the top of `records/` (such as `.DS_Store`
    ///   or non-2-hex names) and non-record entries inside shards (non-`.json`
    ///   files or macOS `._*` AppleDouble dotfiles) are recorded via
    ///   [`SkippedCollector`] without failing.
    /// - Valid records filed in the wrong 2-hex shard remain healthy and
    ///   recoverable: they appear in `rows` with a stderr warning naming both
    ///   the actual and expected shards, and do not mark the listing damaged.
    /// - Unreadable/non-directory 2-hex shards, malformed `.json` record
    ///   filenames (refused before path construction), unreadable/symlinked/
    ///   oversized record files, and records that fail JSON parsing, schema
    ///   major, `verify_record`, or filename binding are recorded in `damaged`,
    ///   while all healthy records still appear in `rows`.
    pub fn scan_records(&self, policy: &BudgetPolicy) -> Result<RecordListing, RecoverError> {
        let records_dir = format!("{}/records", self.display.display());
        let mut walk = WalkTracker::new(policy);
        let dir_budget = policy.apply(ByteBudget::DIR_ENTRIES);
        let shards = match self.root.read_dir_bounded("records", dir_budget) {
            Ok(Some(shards)) => shards,
            Ok(None) => return Err(absent_member_error("scandir", &records_dir)),
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(cannot_read_records(&self.display, &err));
            }
            Err(err) => return Err(fs_read_error(&err, "scandir", &records_dir)),
        };
        walk.visit_dir(&records_dir)?;
        walk.examine_entries(shards.len(), &records_dir)?;

        let mut rows = Vec::new();
        let mut warnings = Vec::new();
        let mut damaged = Vec::new();
        let mut skipped = SkippedCollector::default();

        for shard in shards {
            let Some(shard_name) = shard.name.to_str() else {
                skipped.push(
                    format!("records/{}", shard.name.to_string_lossy()),
                    "not a 2-hex shard directory",
                );
                continue;
            };
            if !is_hex_shard(shard_name) {
                skipped.push(
                    format!("records/{shard_name}"),
                    "not a 2-hex shard directory",
                );
                continue;
            }
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            let files = match self.root.read_dir_bounded(&shard_rel, dir_budget) {
                Ok(Some(files)) => files,
                Ok(None) => {
                    damaged.push(DamagedRecord {
                        id: None,
                        rel_path: shard_rel,
                        error: absent_member_error("scandir", &shard_display).message,
                    });
                    continue;
                }
                Err(err) if err.code == "fs/budget-exceeded" => {
                    return Err(fs_read_error(&err, "scandir", &shard_display));
                }
                Err(err) => {
                    damaged.push(DamagedRecord {
                        id: None,
                        rel_path: shard_rel,
                        error: fs_read_error(&err, "scandir", &shard_display).message,
                    });
                    continue;
                }
            };
            walk.visit_dir(&shard_display)?;
            walk.examine_entries(files.len(), &shard_display)?;

            for file in files {
                let Some(name) = file.name.to_str() else {
                    skipped.push(
                        format!("{shard_rel}/{}", file.name.to_string_lossy()),
                        "not a record file",
                    );
                    continue;
                };
                if !name.ends_with(".json") {
                    skipped.push(format!("{shard_rel}/{name}"), "not a record file");
                    continue;
                }
                if name.starts_with("._") {
                    skipped.push(format!("{shard_rel}/{name}"), "AppleDouble dotfile");
                    continue;
                }
                let id = &name[..name.len() - 5];
                let record_rel = format!("{shard_rel}/{name}");
                let record_display = format!("{shard_display}/{name}");
                if let Err(err) = require_address("record id", id) {
                    walk.accept_record(0, &record_display)?;
                    damaged.push(DamagedRecord {
                        id: None,
                        rel_path: record_rel,
                        error: err.message,
                    });
                    continue;
                }
                let bytes = match self
                    .root
                    .read_file_bounded(&record_rel, policy.apply(ByteBudget::RECORD))
                {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        walk.accept_record(0, &record_display)?;
                        damaged.push(DamagedRecord {
                            id: Some(id.to_string()),
                            rel_path: record_rel,
                            error: absent_member_error("read", &record_display).message,
                        });
                        continue;
                    }
                    Err(err) => {
                        walk.accept_record(0, &record_display)?;
                        damaged.push(DamagedRecord {
                            id: Some(id.to_string()),
                            rel_path: record_rel,
                            error: fs_read_error(&err, "read", &record_display).message,
                        });
                        continue;
                    }
                };
                walk.accept_record(bytes.len(), &record_display)?;
                match parse_and_verify_record(id, &bytes) {
                    Ok(row) => {
                        if shard_name != &id[..2] {
                            warnings.push(wrong_shard_warning(id, shard_name, &record_rel));
                        }
                        rows.push(row);
                    }
                    Err(err) => damaged.push(DamagedRecord {
                        id: Some(id.to_string()),
                        rel_path: record_rel,
                        error: err.message,
                    }),
                }
            }
        }

        // Stable sort by ECMAScript `String(ts)` so equal keys keep read order.
        rows.sort_by_key(|row| js_display(row.ts.as_ref()));
        warnings.sort();
        damaged.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let (skipped, skipped_total) = skipped.into_parts();

        Ok(RecordListing {
            rows,
            warnings,
            damaged,
            skipped,
            skipped_total,
        })
    }

    /// Strict record list: delegates to [`Self::scan_records`] and fails on
    /// the first damaged record or shard while skipping stray non-record
    /// entries. Preserves the strict library contract for callers that want an
    /// all-or-nothing listing (such as containment race harnesses).
    pub fn list_records(&self, policy: &BudgetPolicy) -> Result<Vec<RecordRow>, RecoverError> {
        let listing = self.scan_records(policy)?;
        if let Some(first) = listing.damaged.first() {
            return Err(RecoverError::new(first.error.clone()));
        }
        Ok(listing.rows)
    }

    /// Resolve `--ref <reference>` and verify the chosen record.
    ///
    /// - Full 64-lowercase-hex ids read `records/<id[..2]>/<id>.json` directly
    ///   without enumerating `records/`. Only on a miss do they fall back to
    ///   probing `<id>.json` in other 2-hex shards (recovering a valid
    ///   wrong-shard record with a warning).
    /// - Shorter lowercase-hex prefixes scan the matching shard(s) first,
    ///   refusing whenever any matching shard directory cannot be read,
    ///   skipping non-directory 2-hex entries (`fs/type-mismatch`) with a
    ///   note, and falling back to other shards only when no candidate was
    ///   found in the matching shard(s).
    /// - Non-hex references confirm `records/` is readable and refuse with
    ///   `no record matching <reference>` without constructing any path.
    pub fn resolve_record(
        &self,
        policy: &BudgetPolicy,
        reference: &str,
    ) -> Result<ResolvedRecord, RecoverError> {
        if is_hex_address(reference) {
            return self.read_record_direct(policy, reference);
        }
        self.resolve_record_prefix(policy, reference)
    }

    fn read_record_direct(
        &self,
        policy: &BudgetPolicy,
        id: &str,
    ) -> Result<ResolvedRecord, RecoverError> {
        let shard = &id[..2];
        let rel = format!("records/{shard}/{id}.json");
        let display = format!("{}/{rel}", self.display.display());
        match self
            .root
            .read_file_bounded(&rel, policy.apply(ByteBudget::RECORD))
        {
            Ok(Some(bytes)) => {
                let row = parse_and_verify_record(id, &bytes).map_err(|err| {
                    RecoverError::new(format!(
                        "record {} ({rel}) is damaged: {}",
                        slice12(id),
                        err.message
                    ))
                })?;
                Ok(ResolvedRecord {
                    row,
                    warnings: Vec::new(),
                })
            }
            Ok(None) => self.find_record_in_other_shards(policy, id, None),
            Err(err) if self.is_non_symlink_non_dir(&format!("records/{shard}"), &err) => {
                // If `records/<shard>` is a stray non-directory (not a symlink),
                // note it and probe other shards in case `<id>.json` was moved.
                let shard_rel = format!("records/{shard}");
                let shard_display = format!("{}/{shard_rel}", self.display.display());
                let note = DamagedRecord {
                    id: None,
                    rel_path: shard_rel,
                    error: fs_read_error(&err, "scandir", &shard_display).message,
                }
                .to_string();
                self.find_record_in_other_shards(policy, id, Some(note))
            }
            Err(err) => Err(fs_read_error(&err, "read", &display)),
        }
    }

    /// Fallback for a full 64-hex `--ref` whose expected shard had no
    /// `<id>.json`: probe `<id>.json` in every other 2-hex shard directory.
    /// Runs only after a direct miss, preserving the zero-scan fast path on
    /// ordinary stores.
    fn find_record_in_other_shards(
        &self,
        policy: &BudgetPolicy,
        id: &str,
        initial_warning: Option<String>,
    ) -> Result<ResolvedRecord, RecoverError> {
        let expected_shard = &id[..2];
        let records_dir = format!("{}/records", self.display.display());
        let mut walk = WalkTracker::new(policy);
        let dir_budget = policy.apply(ByteBudget::DIR_ENTRIES);
        let shards = match self.root.read_dir_bounded("records", dir_budget) {
            Ok(Some(shards)) => shards,
            Ok(None) => return Err(absent_member_error("scandir", &records_dir)),
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(cannot_read_records(&self.display, &err));
            }
            Err(err) => return Err(fs_read_error(&err, "scandir", &records_dir)),
        };
        walk.visit_dir(&records_dir)?;
        walk.examine_entries(shards.len(), &records_dir)?;

        let walk_root = self
            .root
            .walk_root()
            .map_err(|err| cannot_read_records(&self.display, &err))?;
        let records_handle = match self.root.walk_open_dir(&walk_root, "records", "records") {
            Ok(Some(dir)) => dir,
            Ok(None) => return Err(absent_member_error("scandir", &records_dir)),
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(cannot_read_records(&self.display, &err));
            }
            Err(err) => return Err(fs_read_error(&err, "scandir", &records_dir)),
        };

        let mut other_shards: Vec<String> = Vec::new();
        let mut skipped = SkippedCollector::default();
        for shard in shards {
            let Some(shard_name) = shard.name.to_str() else {
                skipped.push(
                    format!("records/{}", shard.name.to_string_lossy()),
                    "not a 2-hex shard directory",
                );
                continue;
            };
            if !is_hex_shard(shard_name) {
                skipped.push(
                    format!("records/{shard_name}"),
                    "not a 2-hex shard directory",
                );
                continue;
            }
            if shard_name != expected_shard {
                other_shards.push(shard_name.to_string());
            }
        }
        other_shards.sort();

        let mut warnings: Vec<String> = initial_warning.into_iter().collect();
        let mut first_record_error: Option<RecoverError> = None;
        let mut first_shard_error: Option<RecoverError> = None;

        for shard_name in other_shards {
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            match self
                .root
                .walk_open_dir(&records_handle, &shard_name, &shard_rel)
            {
                Ok(Some(_)) => {}
                Ok(None) => {
                    if first_shard_error.is_none() {
                        first_shard_error = Some(absent_member_error("scandir", &shard_display));
                    }
                    continue;
                }
                Err(err) if self.is_non_symlink_non_dir(&shard_rel, &err) => {
                    warnings.push(
                        DamagedRecord {
                            id: None,
                            rel_path: shard_rel,
                            error: fs_read_error(&err, "scandir", &shard_display).message,
                        }
                        .to_string(),
                    );
                    continue;
                }
                Err(err) => {
                    if first_shard_error.is_none() {
                        first_shard_error = Some(fs_read_error(&err, "scandir", &shard_display));
                    }
                    continue;
                }
            }
            walk.visit_dir(&shard_display)?;

            let alt_rel = format!("{shard_rel}/{id}.json");
            let alt_display = format!("{shard_display}/{id}.json");
            let bytes = match self
                .root
                .read_file_bounded(&alt_rel, policy.apply(ByteBudget::RECORD))
            {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(err) => {
                    walk.accept_record(0, &alt_display)?;
                    if first_record_error.is_none() {
                        first_record_error = Some(fs_read_error(&err, "read", &alt_display));
                    }
                    continue;
                }
            };
            walk.accept_record(bytes.len(), &alt_display)?;
            match parse_and_verify_record(id, &bytes) {
                Ok(row) => {
                    warnings.push(wrong_shard_warning(id, &shard_name, &alt_rel));
                    warnings.sort();
                    warnings.extend(skipped.into_lines());
                    return Ok(ResolvedRecord { row, warnings });
                }
                Err(err) => {
                    if first_record_error.is_none() {
                        first_record_error = Some(RecoverError::new(format!(
                            "record {} ({alt_rel}) is damaged: {}",
                            slice12(id),
                            err.message
                        )));
                    }
                }
            }
        }

        if let Some(err) = first_record_error {
            return Err(err);
        }
        if let Some(err) = first_shard_error {
            return Err(err);
        }
        Err(RecoverError::new(format!("no record matching {id}")))
    }

    fn resolve_record_prefix(
        &self,
        policy: &BudgetPolicy,
        reference: &str,
    ) -> Result<ResolvedRecord, RecoverError> {
        let can_match_hex = reference.len() < 64
            && reference
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        if !can_match_hex {
            self.ensure_records_dir_exists()?;
            return Err(RecoverError::new(format!("no record matching {reference}")));
        }

        let records_dir = format!("{}/records", self.display.display());
        let mut walk = WalkTracker::new(policy);
        let dir_budget = policy.apply(ByteBudget::DIR_ENTRIES);
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut skipped = SkippedCollector::default();
        let mut first_shard_error: Option<RecoverError> = None;

        if reference.len() >= 2 {
            let expected_shard = &reference[..2];
            let shard_rel = format!("records/{expected_shard}");
            let shard_display = format!("{records_dir}/{expected_shard}");
            match self.root.read_dir_bounded(&shard_rel, dir_budget) {
                Ok(Some(files)) => {
                    walk.visit_dir(&shard_display)?;
                    walk.examine_entries(files.len(), &shard_display)?;
                    collect_shard_candidates(
                        expected_shard,
                        &shard_rel,
                        &shard_display,
                        &files,
                        reference,
                        &mut candidates,
                        &mut warnings,
                        &mut skipped,
                    );
                }
                Ok(None) => {}
                Err(err) if self.is_non_symlink_non_dir(&shard_rel, &err) => {
                    // A plain non-directory entry with a 2-hex name cannot hold
                    // shard records; note it and allow fallback to other shards.
                    warnings.push(
                        DamagedRecord {
                            id: None,
                            rel_path: shard_rel,
                            error: fs_read_error(&err, "scandir", &shard_display).message,
                        }
                        .to_string(),
                    );
                }
                Err(err) => return Err(fs_read_error(&err, "scandir", &shard_display)),
            }
            // Fallback to other 2-hex shards ONLY if the canonical shard was
            // absent or held no candidate matching `reference`.
            if candidates.is_empty() {
                let other_shards = self.list_record_shards(
                    &records_dir,
                    dir_budget,
                    &mut walk,
                    &mut skipped,
                    |s| s != expected_shard,
                )?;
                self.scan_prefix_shards(
                    &records_dir,
                    &other_shards,
                    dir_budget,
                    reference,
                    &mut walk,
                    &mut candidates,
                    &mut warnings,
                    &mut skipped,
                    &mut first_shard_error,
                )?;
            }
        } else {
            let all_shards =
                self.list_record_shards(&records_dir, dir_budget, &mut walk, &mut skipped, |_| {
                    true
                })?;
            let matching: Vec<String> = all_shards
                .iter()
                .filter(|s| s.starts_with(reference))
                .cloned()
                .collect();
            self.scan_prefix_shards(
                &records_dir,
                &matching,
                dir_budget,
                reference,
                &mut walk,
                &mut candidates,
                &mut warnings,
                &mut skipped,
                &mut first_shard_error,
            )?;
            // B2: an unreadable matching shard may hold another candidate;
            // refuse before considering any partial candidate set.
            if let Some(err) = first_shard_error {
                return Err(err);
            }
            // Fallback to non-matching shards ONLY if matching shards had no
            // candidate (recovers a valid record moved to the wrong shard).
            if candidates.is_empty() && !reference.is_empty() {
                let non_matching: Vec<String> = all_shards
                    .into_iter()
                    .filter(|s| !s.starts_with(reference))
                    .collect();
                self.scan_prefix_shards(
                    &records_dir,
                    &non_matching,
                    dir_budget,
                    reference,
                    &mut walk,
                    &mut candidates,
                    &mut warnings,
                    &mut skipped,
                    &mut first_shard_error,
                )?;
            }
        }

        // B2: refuse if any scanned shard directory was unreadable, regardless
        // of how many candidates were found in the readable shards.
        if let Some(err) = first_shard_error {
            return Err(err);
        }

        match candidates.len() {
            0 => Err(RecoverError::new(format!("no record matching {reference}"))),
            1 => {
                let candidate = &candidates[0];
                let bytes = match self
                    .root
                    .read_file_bounded(&candidate.rel, policy.apply(ByteBudget::RECORD))
                {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => return Err(absent_member_error("read", &candidate.display)),
                    Err(err) => return Err(fs_read_error(&err, "read", &candidate.display)),
                };
                walk.accept_record(bytes.len(), &candidate.display)?;
                let row = parse_and_verify_record(&candidate.id, &bytes).map_err(|err| {
                    RecoverError::new(format!(
                        "record {} ({}) is damaged: {}",
                        slice12(&candidate.id),
                        candidate.rel,
                        err.message
                    ))
                })?;
                if candidate.shard != &candidate.id[..2] {
                    warnings.push(wrong_shard_warning(
                        &candidate.id,
                        &candidate.shard,
                        &candidate.rel,
                    ));
                }
                warnings.sort();
                warnings.extend(skipped.into_lines());
                Ok(ResolvedRecord { row, warnings })
            }
            n => {
                candidates.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.rel.cmp(&b.rel)));
                let mut labels = Vec::with_capacity(n);
                for candidate in &candidates {
                    let healthy = match self
                        .root
                        .read_file_bounded(&candidate.rel, policy.apply(ByteBudget::RECORD))
                    {
                        Ok(Some(bytes)) => {
                            walk.accept_record(bytes.len(), &candidate.display)?;
                            parse_and_verify_record(&candidate.id, &bytes).is_ok()
                        }
                        Ok(None) | Err(_) => {
                            walk.accept_record(0, &candidate.display)?;
                            false
                        }
                    };
                    if healthy {
                        labels.push(slice12(&candidate.id).to_string());
                    } else {
                        labels.push(format!("{} (damaged)", slice12(&candidate.id)));
                    }
                }
                Err(RecoverError::new(format!(
                    "{reference} matches {n} checkpoints: {}",
                    labels.join(", ")
                )))
            }
        }
    }

    /// Enumerate `records/` and return sorted 2-hex shard names satisfying
    /// `keep`, recording non-2-hex stray entries in `skipped`.
    fn list_record_shards(
        &self,
        records_dir: &str,
        dir_budget: ByteBudget,
        walk: &mut WalkTracker,
        skipped: &mut SkippedCollector,
        keep: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>, RecoverError> {
        let shards = match self.root.read_dir_bounded("records", dir_budget) {
            Ok(Some(shards)) => shards,
            Ok(None) => return Err(absent_member_error("scandir", records_dir)),
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(cannot_read_records(&self.display, &err));
            }
            Err(err) => return Err(fs_read_error(&err, "scandir", records_dir)),
        };
        walk.visit_dir(records_dir)?;
        walk.examine_entries(shards.len(), records_dir)?;

        let mut selected = Vec::new();
        for shard in shards {
            let Some(shard_name) = shard.name.to_str() else {
                skipped.push(
                    format!("records/{}", shard.name.to_string_lossy()),
                    "not a 2-hex shard directory",
                );
                continue;
            };
            if !is_hex_shard(shard_name) {
                skipped.push(
                    format!("records/{shard_name}"),
                    "not a 2-hex shard directory",
                );
                continue;
            }
            if keep(shard_name) {
                selected.push(shard_name.to_string());
            }
        }
        selected.sort();
        Ok(selected)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_prefix_shards(
        &self,
        records_dir: &str,
        shard_names: &[String],
        dir_budget: ByteBudget,
        reference: &str,
        walk: &mut WalkTracker,
        candidates: &mut Vec<Candidate>,
        warnings: &mut Vec<String>,
        skipped: &mut SkippedCollector,
        first_shard_error: &mut Option<RecoverError>,
    ) -> Result<(), RecoverError> {
        for shard_name in shard_names {
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            let files = match self.root.read_dir_bounded(&shard_rel, dir_budget) {
                Ok(Some(files)) => files,
                Ok(None) => {
                    let err = absent_member_error("scandir", &shard_display);
                    if first_shard_error.is_none() {
                        *first_shard_error = Some(err);
                    }
                    continue;
                }
                Err(err) if err.code == "fs/budget-exceeded" => {
                    return Err(fs_read_error(&err, "scandir", &shard_display));
                }
                Err(err) if self.is_non_symlink_non_dir(&shard_rel, &err) => {
                    // A plain non-directory with a 2-hex name cannot hold shard
                    // records; skip it with a note rather than refusing.
                    warnings.push(
                        DamagedRecord {
                            id: None,
                            rel_path: shard_rel,
                            error: fs_read_error(&err, "scandir", &shard_display).message,
                        }
                        .to_string(),
                    );
                    continue;
                }
                Err(err) => {
                    let mapped = fs_read_error(&err, "scandir", &shard_display);
                    if first_shard_error.is_none() {
                        *first_shard_error = Some(mapped);
                    }
                    continue;
                }
            };
            walk.visit_dir(&shard_display)?;
            walk.examine_entries(files.len(), &shard_display)?;
            collect_shard_candidates(
                shard_name,
                &shard_rel,
                &shard_display,
                &files,
                reference,
                candidates,
                warnings,
                skipped,
            );
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_shard_candidates(
    shard_name: &str,
    shard_rel: &str,
    shard_display: &str,
    files: &[DirEntryInfo],
    reference: &str,
    candidates: &mut Vec<Candidate>,
    warnings: &mut Vec<String>,
    skipped: &mut SkippedCollector,
) {
    for file in files {
        let Some(name) = file.name.to_str() else {
            skipped.push(
                format!("{shard_rel}/{}", file.name.to_string_lossy()),
                "not a record file",
            );
            continue;
        };
        if !name.ends_with(".json") {
            skipped.push(format!("{shard_rel}/{name}"), "not a record file");
            continue;
        }
        if name.starts_with("._") {
            skipped.push(format!("{shard_rel}/{name}"), "AppleDouble dotfile");
            continue;
        }
        let id = &name[..name.len() - 5];
        let record_rel = format!("{shard_rel}/{name}");
        if let Err(err) = require_address("record id", id) {
            warnings.push(
                DamagedRecord {
                    id: None,
                    rel_path: record_rel,
                    error: err.message,
                }
                .to_string(),
            );
            continue;
        }
        if id.starts_with(reference) {
            candidates.push(Candidate {
                shard: shard_name.to_string(),
                id: id.to_string(),
                rel: record_rel,
                display: format!("{shard_display}/{name}"),
            });
        }
    }
}
