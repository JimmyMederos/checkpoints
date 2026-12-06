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
//! other 2-hex shards only after a direct miss, a damaged direct copy, or a
//! plain non-directory at `records/<id[..2]>`.
//!
//! Prefix `--ref` lookups gather candidate filenames from every 2-hex shard
//! (names-only listing, without reading unrelated records) so a wrong-shard
//! record sharing a prefix with a properly filed record is never missed. They
//! refuse if any scanned 2-hex shard directory cannot be read (including
//! symlinks), skip plain non-directory 2-hex entries and malformed `.json`
//! names through the capped `skipped:` collector, deduplicate copies of the
//! same 64-hex id across shards (canonical shard first), and refuse whenever
//! more than one distinct checkpoint id matches the prefix.

use std::collections::{BTreeMap, HashSet};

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

fn damaged_copy_recovered_warning(
    id: &str,
    damaged_rel: &str,
    reason: &str,
    recovered_rel: &str,
) -> String {
    format!(
        "warning: {} ({damaged_rel}): copy was damaged ({reason}); recovered valid copy from {recovered_rel}",
        slice12(id)
    )
}

fn is_symlink_or_budget_error(err: &CheckpointError) -> bool {
    err.code == "fs/budget-exceeded"
        || (err.code == "fs/type-mismatch"
            && err
                .detail
                .get("actual")
                .and_then(JsonValue::as_str)
                .is_some_and(|actual| actual.starts_with("symlink")))
}

/// One 64-hex record filename matched during a prefix scan.
struct Candidate {
    shard: String,
    id: String,
    rel: String,
    display: String,
}

/// Captured direct-copy damage preserved when probing other shards for a valid
/// copy of the same id (D3).
struct DirectDamage {
    rel: String,
    reason: String,
    error: RecoverError,
}

/// Order copies of the same record id deterministically: canonical shard
/// (`shard == &id[..2]`) first, then other shards in lexicographic order.
fn sort_id_copies(id: &str, copies: &mut [Candidate]) {
    let expected = &id[..2];
    copies.sort_by(|a, b| {
        (a.shard != expected)
            .cmp(&(b.shard != expected))
            .then_with(|| a.shard.cmp(&b.shard))
            .then_with(|| a.rel.cmp(&b.rel))
    });
}

impl StoreRoot {
    /// If a 2-hex shard entry failed `fs/type-mismatch` because it is a plain
    /// non-directory (regular or special file, NOT a symlink), return a concise
    /// reason suitable for a `skipped:` notice on the shard path itself.
    /// Verified via no-follow `metadata` (`lstat`) because Linux
    /// `openat(O_DIRECTORY | O_NOFOLLOW)` reports `ENOTDIR` for symlinks too.
    fn non_symlink_non_dir_reason(
        &self,
        shard_rel: &str,
        err: &CheckpointError,
    ) -> Option<&'static str> {
        if err.code != "fs/type-mismatch" {
            return None;
        }
        match self.root.metadata(shard_rel) {
            Ok(Some(meta)) => match meta.kind {
                EntryKind::File => Some("not a shard directory (fs/type-mismatch: regular file)"),
                EntryKind::Other => Some("not a shard directory (fs/type-mismatch: special file)"),
                EntryKind::Dir | EntryKind::Symlink | EntryKind::Unknown => None,
            },
            Ok(None) | Err(_) => None,
        }
    }

    /// Confirm `<store>/records` exists and is a readable real directory.
    /// Used when a non-hex ref is given so an absent, unreadable, or symlinked
    /// `records/` reports its own error rather than `no record matching <ref>`.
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
    ///   recoverable: they appear in `rows` (deduplicated by verified id when
    ///   the same id appears in multiple shards) with a stderr warning naming
    ///   both the actual and expected shards, and do not mark the listing
    ///   damaged.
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
        let mut seen_valid_ids: HashSet<String> = HashSet::new();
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
                        if seen_valid_ids.insert(row.id.clone()) {
                            rows.push(row);
                        }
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
    ///   without enumerating `records/`. Only on a miss, a damaged direct copy,
    ///   or a plain non-directory at `records/<id[..2]>` do they fall back to
    ///   probing `<id>.json` in other 2-hex shards (recovering a valid
    ///   wrong-shard copy with a warning naming the locations).
    /// - Shorter lowercase-hex prefixes gather candidate filenames across every
    ///   2-hex shard (names-only listing), refusing whenever any 2-hex shard
    ///   directory cannot be read (including symlinks), skipping plain
    ///   non-directory 2-hex entries and malformed `.json` filenames via the
    ///   capped `skipped:` collector, and refusing when more than one distinct
    ///   checkpoint id matches.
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
        let shard_rel = format!("records/{shard}");
        let rel = format!("{shard_rel}/{id}.json");
        let display = format!("{}/{rel}", self.display.display());
        match self
            .root
            .read_file_bounded(&rel, policy.apply(ByteBudget::RECORD))
        {
            Ok(Some(bytes)) => match parse_and_verify_record(id, &bytes) {
                Ok(row) => Ok(ResolvedRecord {
                    row,
                    warnings: Vec::new(),
                }),
                Err(err) => {
                    // D3: if the canonical copy is damaged, check other shards
                    // for a valid copy of the same id before refusing.
                    let direct_err = RecoverError::new(format!(
                        "record {} ({rel}) is damaged: {}",
                        slice12(id),
                        err.message
                    ));
                    self.find_record_in_other_shards(
                        policy,
                        id,
                        None,
                        Some(DirectDamage {
                            rel,
                            reason: err.message,
                            error: direct_err,
                        }),
                    )
                }
            },
            Ok(None) => self.find_record_in_other_shards(policy, id, None, None),
            Err(err) => {
                if let Some(reason) = self.non_symlink_non_dir_reason(&shard_rel, &err) {
                    // `records/<shard>` is a plain non-directory (not a
                    // symlink); note it under `skipped:` on the shard path
                    // itself and probe other shards for `<id>.json`.
                    return self.find_record_in_other_shards(
                        policy,
                        id,
                        Some((shard_rel, reason)),
                        None,
                    );
                }
                Err(fs_read_error(&err, "read", &display))
            }
        }
    }

    /// Fallback for a full 64-hex `--ref` whose canonical path missed, hit a
    /// damaged direct copy, or hit a plain non-directory at `records/<shard>`:
    /// probe `<id>.json` in every other 2-hex shard directory. Runs only after
    /// the direct path fails to verify, preserving the zero-scan fast path on
    /// ordinary stores.
    fn find_record_in_other_shards(
        &self,
        policy: &BudgetPolicy,
        id: &str,
        initial_skipped: Option<(String, &'static str)>,
        direct_damage: Option<DirectDamage>,
    ) -> Result<ResolvedRecord, RecoverError> {
        let expected_shard = &id[..2];
        let records_dir = format!("{}/records", self.display.display());
        let mut walk = WalkTracker::new(policy);
        let dir_budget = policy.apply(ByteBudget::DIR_ENTRIES);
        let mut skipped = SkippedCollector::default();
        if let Some((rel, reason)) = initial_skipped {
            skipped.push(rel, reason);
        }
        let all_shards =
            match self.list_record_shards(&records_dir, dir_budget, &mut walk, &mut skipped) {
                Ok(shards) => shards,
                Err(err) if err.message.contains("fs/budget-exceeded") => return Err(err),
                Err(err) => return Err(direct_damage.map_or(err, |d| d.error)),
            };

        let walk_root = self
            .root
            .walk_root()
            .map_err(|err| cannot_read_records(&self.display, &err))?;
        let records_handle = match self.root.walk_open_dir(&walk_root, "records", "records") {
            Ok(Some(dir)) => dir,
            Ok(None) => {
                return Err(direct_damage
                    .map_or_else(|| absent_member_error("scandir", &records_dir), |d| d.error));
            }
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(direct_damage
                    .map_or_else(|| cannot_read_records(&self.display, &err), |d| d.error));
            }
            Err(err) => return Err(fs_read_error(&err, "scandir", &records_dir)),
        };

        let other_shards: Vec<String> = all_shards
            .into_iter()
            .filter(|s| s != expected_shard)
            .collect();

        let mut first_alt_damage: Option<(String, String, RecoverError)> = None;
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
                Err(err) => {
                    if let Some(reason) = self.non_symlink_non_dir_reason(&shard_rel, &err) {
                        skipped.push(shard_rel, reason);
                        continue;
                    }
                    if err.code == "fs/type-mismatch" {
                        // A symlinked shard (not a plain non-directory) is a
                        // containment violation: refuse immediately and never
                        // follow the link.
                        return Err(fs_read_error(&err, "scandir", &shard_display));
                    }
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
                Err(err) if is_symlink_or_budget_error(&err) => {
                    return Err(fs_read_error(&err, "read", &alt_display));
                }
                Err(err) => {
                    walk.accept_record(0, &alt_display)?;
                    if first_alt_damage.is_none() {
                        let mapped = fs_read_error(&err, "read", &alt_display);
                        let reason = mapped.message.clone();
                        first_alt_damage = Some((alt_rel, reason, mapped));
                    }
                    continue;
                }
            };
            walk.accept_record(bytes.len(), &alt_display)?;
            match parse_and_verify_record(id, &bytes) {
                Ok(row) => {
                    let mut warnings = vec![wrong_shard_warning(id, &shard_name, &alt_rel)];
                    if let Some(damage) = &direct_damage {
                        warnings.push(damaged_copy_recovered_warning(
                            id,
                            &damage.rel,
                            &damage.reason,
                            &alt_rel,
                        ));
                    }
                    if let Some((bad_rel, bad_reason, _)) = &first_alt_damage {
                        warnings.push(damaged_copy_recovered_warning(
                            id, bad_rel, bad_reason, &alt_rel,
                        ));
                    }
                    warnings.sort();
                    warnings.extend(skipped.into_lines());
                    return Ok(ResolvedRecord { row, warnings });
                }
                Err(err) => {
                    if first_alt_damage.is_none() {
                        let damage = RecoverError::new(format!(
                            "record {} ({alt_rel}) is damaged: {}",
                            slice12(id),
                            err.message
                        ));
                        first_alt_damage = Some((alt_rel, err.message, damage));
                    }
                }
            }
        }

        if let Some(damage) = direct_damage {
            return Err(damage.error);
        }
        if let Some((_, _, err)) = first_alt_damage {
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
        let mut skipped = SkippedCollector::default();
        let mut first_shard_error: Option<RecoverError> = None;

        // S1: scan candidate filenames across EVERY 2-hex shard so a valid
        // record moved to another shard can never be hidden by a properly filed
        // record sharing the same prefix.
        let all_shards =
            self.list_record_shards(&records_dir, dir_budget, &mut walk, &mut skipped)?;
        self.scan_prefix_shards(
            &records_dir,
            &all_shards,
            dir_budget,
            reference,
            &mut walk,
            &mut candidates,
            &mut skipped,
            &mut first_shard_error,
        )?;

        // B2 / S1: refuse whenever any scanned 2-hex shard directory could not
        // be read, regardless of candidate count.
        if let Some(err) = first_shard_error {
            return Err(err);
        }

        // Group candidates by 64-hex id so duplicate copies of the SAME
        // checkpoint in two shards resolve deterministically (canonical first,
        // falling back to a valid wrong-shard copy if canonical is damaged)
        // rather than refusing the same id as ambiguous.
        let mut by_id: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
        for candidate in candidates {
            by_id
                .entry(candidate.id.clone())
                .or_default()
                .push(candidate);
        }

        match by_id.len() {
            0 => Err(RecoverError::new(format!("no record matching {reference}"))),
            1 => {
                let (id, mut copies) = by_id.into_iter().next().expect("len == 1");
                sort_id_copies(&id, &mut copies);
                let mut first_damage: Option<DirectDamage> = None;

                for (idx, copy) in copies.iter().enumerate() {
                    let bytes = match self
                        .root
                        .read_file_bounded(&copy.rel, policy.apply(ByteBudget::RECORD))
                    {
                        Ok(Some(bytes)) => bytes,
                        Ok(None) => {
                            walk.accept_record(0, &copy.display)?;
                            let err = absent_member_error("read", &copy.display);
                            if first_damage.is_none() {
                                first_damage = Some(DirectDamage {
                                    rel: copy.rel.clone(),
                                    reason: err.message.clone(),
                                    error: err,
                                });
                            }
                            continue;
                        }
                        Err(err) if is_symlink_or_budget_error(&err) => {
                            return Err(fs_read_error(&err, "read", &copy.display));
                        }
                        Err(err) => {
                            walk.accept_record(0, &copy.display)?;
                            let mapped = fs_read_error(&err, "read", &copy.display);
                            if first_damage.is_none() {
                                first_damage = Some(DirectDamage {
                                    rel: copy.rel.clone(),
                                    reason: mapped.message.clone(),
                                    error: mapped,
                                });
                            }
                            continue;
                        }
                    };
                    walk.accept_record(bytes.len(), &copy.display)?;
                    match parse_and_verify_record(&copy.id, &bytes) {
                        Ok(row) => {
                            let mut warnings: Vec<String> = Vec::new();
                            if copy.shard != copy.id[..2] {
                                warnings.push(wrong_shard_warning(
                                    &copy.id,
                                    &copy.shard,
                                    &copy.rel,
                                ));
                            }
                            if let Some(damage) = &first_damage {
                                warnings.push(damaged_copy_recovered_warning(
                                    &copy.id,
                                    &damage.rel,
                                    &damage.reason,
                                    &copy.rel,
                                ));
                            }
                            for extra in &copies[idx + 1..] {
                                if extra.shard != extra.id[..2] {
                                    warnings.push(format!(
                                        "warning: {} ({}): duplicate copy in shard {:?}, expected {:?}",
                                        slice12(&extra.id),
                                        extra.rel,
                                        extra.shard,
                                        &extra.id[..2]
                                    ));
                                }
                            }
                            warnings.sort();
                            warnings.extend(skipped.into_lines());
                            return Ok(ResolvedRecord { row, warnings });
                        }
                        Err(err) => {
                            let damage = RecoverError::new(format!(
                                "record {} ({}) is damaged: {}",
                                slice12(&copy.id),
                                copy.rel,
                                err.message
                            ));
                            if first_damage.is_none() {
                                first_damage = Some(DirectDamage {
                                    rel: copy.rel.clone(),
                                    reason: err.message,
                                    error: damage,
                                });
                            }
                        }
                    }
                }
                Err(first_damage.map(|d| d.error).unwrap_or_else(|| {
                    RecoverError::new(format!("no record matching {reference}"))
                }))
            }
            n => {
                let mut labels = Vec::with_capacity(n);
                for (id, mut copies) in by_id {
                    sort_id_copies(&id, &mut copies);
                    let mut healthy = false;
                    for copy in &copies {
                        match self
                            .root
                            .read_file_bounded(&copy.rel, policy.apply(ByteBudget::RECORD))
                        {
                            Ok(Some(bytes)) => {
                                walk.accept_record(bytes.len(), &copy.display)?;
                                if parse_and_verify_record(&copy.id, &bytes).is_ok() {
                                    healthy = true;
                                    break;
                                }
                            }
                            Ok(None) => {
                                walk.accept_record(0, &copy.display)?;
                            }
                            Err(err) if err.code == "fs/budget-exceeded" => {
                                return Err(fs_read_error(&err, "read", &copy.display));
                            }
                            Err(_) => {
                                walk.accept_record(0, &copy.display)?;
                            }
                        }
                    }
                    if healthy {
                        labels.push(slice12(&id).to_string());
                    } else {
                        labels.push(format!("{} (damaged)", slice12(&id)));
                    }
                }
                Err(RecoverError::new(format!(
                    "{reference} matches {n} checkpoints: {}",
                    labels.join(", ")
                )))
            }
        }
    }

    /// Enumerate `records/` and return all sorted 2-hex shard names, recording
    /// non-2-hex stray entries in `skipped`.
    fn list_record_shards(
        &self,
        records_dir: &str,
        dir_budget: ByteBudget,
        walk: &mut WalkTracker,
        skipped: &mut SkippedCollector,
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
            selected.push(shard_name.to_string());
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
                Err(err) => {
                    if let Some(reason) = self.non_symlink_non_dir_reason(&shard_rel, &err) {
                        // A plain non-directory with a 2-hex name cannot hold
                        // shard records; skip it with a capped `skipped:` note.
                        skipped.push(shard_rel, reason);
                        continue;
                    }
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
                skipped,
            );
        }
        Ok(())
    }
}

fn collect_shard_candidates(
    shard_name: &str,
    shard_rel: &str,
    shard_display: &str,
    files: &[DirEntryInfo],
    reference: &str,
    candidates: &mut Vec<Candidate>,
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
            skipped.push(record_rel, err.message);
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
