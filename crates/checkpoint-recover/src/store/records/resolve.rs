//! Direct full-id and prefix `--ref` record resolution for [`StoreRoot`].
//!
//! Full 64-lowercase-hex `--ref` ids read `records/<id[..2]>/<id>.json`
//! directly without scanning `records/`, falling back to probing `<id>.json` in
//! every other real directory directly under `records/` (one level deep,
//! matching base) and directly at `records/<id>.json` only after a direct miss,
//! a damaged direct copy, or a plain non-directory at `records/<id[..2]>`.
//!
//! Prefix `--ref` lookups gather candidate filenames from every real directory
//! directly under `records/` (one level deep, names-only listing without
//! reading unrelated records) plus any top-level `records/<64-hex>.json` plain
//! files, so a misplaced record in either location sharing a prefix with a
//! properly filed record is never hidden. They refuse if any directory cannot
//! be read, is a symlink, or has a non-UTF-8 name, skip plain non-record
//! non-directory entries and malformed `.json` names through the capped
//! `skipped:` collector, deduplicate copies of the same 64-hex id across
//! locations (canonical shard first), and refuse whenever more than one
//! distinct checkpoint id matches.

use std::collections::BTreeMap;

use checkpoint_format::{CheckpointError, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, PlatformDir};

use super::{
    non_utf8_dir_error, parse_and_verify_record, top_level_record_id, wrong_shard_warning,
};
use crate::store::{
    absent_member_error, fs_read_error, is_hex_address, require_address, ResolvedRecord,
    SkippedCollector, StoreRoot, WalkTracker,
};
use crate::{slice12, RecoverError};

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

fn unread_extra_copy_warning(id: &str, actual_shard: &str, rel_path: &str) -> String {
    if actual_shard.is_empty() {
        format!(
            "warning: {} ({rel_path}): another file named for this id at the top of records/ (not read), expected shard {:?}",
            slice12(id),
            &id[..2]
        )
    } else {
        format!(
            "warning: {} ({rel_path}): another file named for this id in shard {actual_shard:?} (not read), expected {:?}",
            slice12(id),
            &id[..2]
        )
    }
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
/// `shard` is `""` when the file sits directly at `records/<id>.json`.
struct Candidate {
    shard: String,
    id: String,
    rel: String,
    display: String,
}

/// Captured direct-copy damage preserved when probing other locations for a
/// valid copy of the same id (D3).
struct DirectDamage {
    rel: String,
    reason: String,
    error: RecoverError,
}

/// Order copies of the same record id deterministically: canonical shard
/// (`shard == &id[..2]`) first, then other locations in lexicographic order.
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
    /// Resolve `--ref <reference>` and verify the chosen record.
    ///
    /// - Full 64-lowercase-hex ids read `records/<id[..2]>/<id>.json` directly
    ///   without enumerating `records/`. Only on a miss, a damaged direct copy,
    ///   or a plain non-directory at `records/<id[..2]>` do they fall back to
    ///   probing `<id>.json` in every other real directory directly under
    ///   `records/` and directly at `records/<id>.json` (recovering a valid
    ///   copy with a warning naming the locations).
    /// - Shorter lowercase-hex prefixes gather candidate filenames across every
    ///   real directory directly under `records/` (one level deep, names-only
    ///   listing) plus any top-level `records/<64-hex>.json` plain files,
    ///   refusing whenever any directory cannot be read, is a symlink, or has a
    ///   non-UTF-8 name, skipping plain non-record entries and malformed
    ///   `.json` filenames via the capped `skipped:` collector, and refusing
    ///   when more than one distinct checkpoint id matches.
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
                    // D3: if the canonical copy is damaged, check other
                    // directories under `records/` and top-level `records/<id>.json`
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
                    // itself and probe other locations for `<id>.json`.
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
    /// probe `<id>.json` in every other real directory directly under
    /// `records/` (one level deep) and at top-level `records/<id>.json`. Runs
    /// only after the direct path fails to verify, preserving the zero-scan
    /// fast path on ordinary stores.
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
        let (records_handle, entries) =
            match self.open_records_and_list(&records_dir, dir_budget, &mut walk) {
                Ok(pair) => pair,
                Err(err) if err.message.contains("fs/budget-exceeded") => return Err(err),
                Err(err) => return Err(direct_damage.map_or(err, |d| d.error)),
            };

        let mut other_entries: Vec<String> = Vec::new();
        let mut first_shard_error: Option<RecoverError> = None;
        for entry in entries {
            let Some(name) = entry.name.to_str() else {
                if matches!(entry.kind, EntryKind::File | EntryKind::Other) {
                    skipped.push(
                        format!("records/{}", entry.name.to_string_lossy()),
                        "non-UTF-8 non-directory entry",
                    );
                } else if first_shard_error.is_none() {
                    first_shard_error =
                        Some(non_utf8_dir_error(&records_dir, &entry.name, entry.kind));
                }
                continue;
            };
            if name != expected_shard {
                other_entries.push(name.to_string());
            }
        }
        other_entries.sort();

        let file_name = format!("{id}.json");
        let mut first_alt_damage: Option<(String, String, RecoverError)> = None;

        for shard_name in other_entries {
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            let (actual_shard, alt_rel, alt_display) =
                match self
                    .root
                    .walk_open_listed_dir(&records_handle, &shard_name, &shard_rel)
                {
                    Ok(Some(shard_handle)) => {
                        walk.visit_dir(&shard_display)?;
                        let alt_rel = format!("{shard_rel}/{file_name}");
                        let alt_display = format!("{shard_display}/{file_name}");
                        // Probe presence through the opened directory handle first
                        // so a directory whose name fails `validate_rel_path` (e.g.
                        // trailing dot) does not error unless `<id>.json` actually
                        // sits inside it.
                        match self.root.walk_metadata(&shard_handle, &file_name, &alt_rel) {
                            Ok(Some(_)) => {}
                            Ok(None) => continue,
                            Err(err) => {
                                walk.accept_record(0, &alt_display)?;
                                if first_alt_damage.is_none() {
                                    let mapped = fs_read_error(&err, "read", &alt_display);
                                    let reason = mapped.message.clone();
                                    first_alt_damage = Some((alt_rel, reason, mapped));
                                }
                                continue;
                            }
                        }
                        (shard_name.as_str(), alt_rel, alt_display)
                    }
                    Ok(None) => {
                        if first_shard_error.is_none() {
                            first_shard_error =
                                Some(absent_member_error("scandir", &shard_display));
                        }
                        continue;
                    }
                    Err(err) => {
                        if let Some(reason) = self.non_symlink_non_dir_reason_in(
                            &records_handle,
                            &shard_name,
                            &shard_rel,
                            &err,
                        ) {
                            if shard_name == file_name {
                                // Top-level `records/<id>.json` plain file: probe
                                // and verify it just like an other-shard copy.
                                ("", shard_rel, shard_display)
                            } else if top_level_record_id(&shard_name).is_some() {
                                // Top-level record file for a different id.
                                continue;
                            } else {
                                skipped.push(shard_rel, reason);
                                continue;
                            }
                        } else if err.code == "fs/type-mismatch" {
                            // A symlinked directory or top-level symlink (not a
                            // plain non-directory) is a containment violation:
                            // refuse immediately and never follow the link. If we
                            // entered fallback from a damaged direct copy, mention
                            // both (N4).
                            let symlink_err = fs_read_error(&err, "scandir", &shard_display);
                            if let Some(damage) = direct_damage {
                                return Err(RecoverError::new(format!(
                                    "{}; fallback also refused symlinked shard: {}",
                                    damage.error.message, symlink_err.message
                                )));
                            }
                            return Err(symlink_err);
                        } else {
                            if first_shard_error.is_none() {
                                first_shard_error =
                                    Some(fs_read_error(&err, "scandir", &shard_display));
                            }
                            continue;
                        }
                    }
                };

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
                    let mut warnings = vec![wrong_shard_warning(id, actual_shard, &alt_rel)];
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

        // S1 + B1: scan candidate filenames across EVERY real directory
        // directly under `records/` (one level deep, whatever its name) plus
        // any top-level `records/<64-hex>.json` plain file, refusing if any
        // top-level directory is unreadable, symlinked, or non-UTF-8.
        let (records_handle, entries) =
            self.open_records_and_list(&records_dir, dir_budget, &mut walk)?;
        let mut entry_names: Vec<String> = Vec::new();
        for entry in entries {
            let Some(name) = entry.name.to_str() else {
                if matches!(entry.kind, EntryKind::File | EntryKind::Other) {
                    skipped.push(
                        format!("records/{}", entry.name.to_string_lossy()),
                        "non-UTF-8 non-directory entry",
                    );
                } else if first_shard_error.is_none() {
                    first_shard_error =
                        Some(non_utf8_dir_error(&records_dir, &entry.name, entry.kind));
                }
                continue;
            };
            entry_names.push(name.to_string());
        }
        entry_names.sort();

        self.scan_prefix_shards(
            &records_handle,
            &records_dir,
            &entry_names,
            dir_budget,
            reference,
            &mut walk,
            &mut candidates,
            &mut skipped,
            &mut first_shard_error,
        )?;

        // B2 / S1 / B1(b): refuse whenever any scanned directory could not be
        // read, is non-UTF-8, or any top-level entry is a symlink, regardless
        // of candidate count.
        if let Some(err) = first_shard_error {
            return Err(err);
        }

        // Group candidates by 64-hex id so duplicate copies of the SAME
        // checkpoint across locations resolve deterministically (canonical
        // first, falling back to a valid copy if canonical is damaged) rather
        // than refusing the same id as ambiguous.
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
                                warnings.push(unread_extra_copy_warning(
                                    &extra.id,
                                    &extra.shard,
                                    &extra.rel,
                                ));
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

    #[allow(clippy::too_many_arguments)]
    fn scan_prefix_shards(
        &self,
        records_handle: &PlatformDir,
        records_dir: &str,
        entry_names: &[String],
        dir_budget: ByteBudget,
        reference: &str,
        walk: &mut WalkTracker,
        candidates: &mut Vec<Candidate>,
        skipped: &mut SkippedCollector,
        first_shard_error: &mut Option<RecoverError>,
    ) -> Result<(), RecoverError> {
        for shard_name in entry_names {
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            let shard_handle =
                match self
                    .root
                    .walk_open_listed_dir(records_handle, shard_name, &shard_rel)
                {
                    Ok(Some(dir)) => dir,
                    Ok(None) => {
                        let err = absent_member_error("scandir", &shard_display);
                        if first_shard_error.is_none() {
                            *first_shard_error = Some(err);
                        }
                        continue;
                    }
                    Err(err) => {
                        if let Some(reason) = self.non_symlink_non_dir_reason_in(
                            records_handle,
                            shard_name,
                            &shard_rel,
                            &err,
                        ) {
                            // B1(a): a plain file directly under `records/`
                            // named `<64-hex>.json` is a misplaced record
                            // candidate rather than a skipped stray file.
                            if let Some(id) = top_level_record_id(shard_name) {
                                if id.starts_with(reference) {
                                    candidates.push(Candidate {
                                        shard: String::new(),
                                        id: id.to_string(),
                                        rel: shard_rel,
                                        display: shard_display,
                                    });
                                }
                                continue;
                            }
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
            let files = match self.root.walk_list(&shard_handle, &shard_rel, dir_budget) {
                Ok(files) => files,
                Err(err) if err.code == "fs/budget-exceeded" => {
                    return Err(fs_read_error(&err, "scandir", &shard_display));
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
