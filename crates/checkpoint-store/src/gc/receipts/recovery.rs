//! Preflight and restore interrupted GC transitions; never resume deletion.

use super::{
    line, pack_transition_rel, parse_pending_swept_rows, transition_rel, write_plain, PendingRun,
    RECEIPT_BUDGET,
};
use crate::gc::plan::resolve_entry_kind;
use checkpoint_format::error::refusal;
use checkpoint_format::{iso_ms_utc, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir, PublishOptions};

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
    // pending-run index -> blob ids dropped from finished (0-byte) packs
    let mut finished_packs: std::collections::BTreeMap<usize, std::collections::BTreeSet<String>> =
        Default::default();
    // pending-run index -> (kind, id) of finished (0-byte) loose removals
    let mut finished_loose: std::collections::BTreeMap<
        usize,
        std::collections::BTreeSet<(String, String)>,
    > = Default::default();
    for (run_index, run) in pending.iter().enumerate() {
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
        for pack in &run.packs {
            if !expected.insert(format!("pack-{}", pack.name)) {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a pending GC run claims the same pack more than once",
                    JsonObject::from([
                        ("run", JsonValue::from(run.run.as_str())),
                        ("pack", JsonValue::from(pack.name.as_str())),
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
                let rel = format!("{removals_rel}/{name}");
                let Some(entry_kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
                    continue;
                };
                if entry_kind != EntryKind::File {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "a pending GC run contains an unexplained removal transition",
                        JsonObject::from([
                            ("run", JsonValue::from(run.run.as_str())),
                            ("name", JsonValue::from(name)),
                            ("kind", JsonValue::from(entry_kind.describe())),
                        ]),
                    ));
                }
                if checkpoint_fs::is_removal_marker_name(name) {
                    let Some(meta) = authority.metadata(&rel)? else {
                        continue;
                    };
                    if meta.kind != EntryKind::File
                        || (meta.len != 0
                            && !has_finished_expected_transition(
                                authority,
                                &removals_rel,
                                &expected,
                            )?)
                    {
                        return Err(refusal(
                            "gc/cannot-assess",
                            "a pending GC run contains an unexplained removal transition",
                            JsonObject::from([
                                ("run", JsonValue::from(run.run.as_str())),
                                ("name", JsonValue::from(name)),
                                ("kind", JsonValue::from(meta.kind.describe())),
                            ]),
                        ));
                    }
                    continue;
                }
                if !expected.contains(name) {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "a pending GC run contains an unexplained removal transition",
                        JsonObject::from([
                            ("run", JsonValue::from(run.run.as_str())),
                            ("name", JsonValue::from(name)),
                            ("kind", JsonValue::from(entry_kind.describe())),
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
                finished_loose
                    .entry(run_index)
                    .or_default()
                    .insert((kind.to_string(), id.to_string()));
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
        for pack in &run.packs {
            let name = &pack.name;
            let staged_rel = pack_transition_rel(&run.run, name);
            let Some(staged) = authority.open_regular_file(&staged_rel)? else {
                continue;
            };
            let len = staged
                .metadata()
                .map_err(|e| checkpoint_fs::error::io(e, "fstat", &staged_rel))?
                .len();
            if len == 0 {
                // Finished (0-byte marker) transition: nothing to put back, but
                // record the dropped objects so recovery preserves their
                // swept provenance.
                if !pack.dropped.is_empty() {
                    finished_packs
                        .entry(run_index)
                        .or_default()
                        .extend(pack.dropped.iter().cloned());
                }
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
                let rel = format!("{removals_rel}/{name}");
                let Some(entry_kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
                    continue;
                };
                if entry_kind != EntryKind::File {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "a pending GC run gained an unexplained removal transition during recovery",
                        JsonObject::from([
                            ("run", JsonValue::from(run.run.as_str())),
                            ("name", JsonValue::from(name)),
                        ]),
                    ));
                }
                if checkpoint_fs::is_removal_marker_name(name) {
                    let Some(meta) = authority.metadata(&rel)? else {
                        continue;
                    };
                    if meta.kind != EntryKind::File
                        || (meta.len != 0
                            && !has_finished_expected_transition(
                                authority,
                                &removals_rel,
                                &expected,
                            )?)
                    {
                        return Err(refusal(
                            "gc/cannot-assess",
                            "a pending GC run gained an unexplained removal transition during recovery",
                            JsonObject::from([
                                ("run", JsonValue::from(run.run.as_str())),
                                ("name", JsonValue::from(name)),
                            ]),
                        ));
                    }
                    continue;
                }
                if !expected.contains(name) {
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
    // present at the canonical pack name is reused ONLY after verifying it is
    // a durable regular pack whose header, index, and entry bodies validate
    // and contain every expected object.
    let mut pack_restore_plan: Vec<(String, PackCopy)> = Vec::new();
    let mut salvage_plan: Vec<PackSalvage> = Vec::new();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut reused_parents = std::collections::BTreeSet::new();
    for (rel, candidates) in pack_candidates {
        if authority.metadata(&rel)?.is_some() {
            let required: Vec<checkpoint_cas::pack::RawHash> = candidates[0]
                .pack
                .index
                .entries
                .iter()
                .map(|entry| entry.hash)
                .collect();
            match crate::publish::verify_existing_pack_file(
                authority,
                &rel,
                &candidates[0].pack.name,
                &required,
            )? {
                crate::publish::ExistingPackSync::Synced => {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if let Some((parent, _)) = rel.rsplit_once('/') {
                        reused_parents.insert(parent.to_string());
                    }
                    continue;
                }
                crate::publish::ExistingPackSync::NeedsReplace(_) => {
                    // Do not carry a replace decision forward: the publish step
                    // below re-checks the destination fresh and only replaces
                    // an inode verified at that step.
                }
            }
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
    #[cfg(test)]
    tests::run_after_preflight();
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some((parent, _)) = rel.rsplit_once('/') {
                reused_parents.insert(parent.to_string());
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
        let mut replace_verified_id = None;
        if authority.metadata(&rel)?.is_some() {
            let required: Vec<checkpoint_cas::pack::RawHash> = chosen
                .index
                .entries
                .iter()
                .map(|entry| entry.hash)
                .collect();
            match crate::publish::verify_existing_pack_file(
                authority,
                &rel,
                &chosen.name,
                &required,
            )? {
                crate::publish::ExistingPackSync::Synced => {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if let Some((parent, _)) = rel.rsplit_once('/') {
                        reused_parents.insert(parent.to_string());
                    }
                    continue;
                }
                crate::publish::ExistingPackSync::NeedsReplace(verified_id) => {
                    replace_verified_id = Some(verified_id);
                }
            }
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
        #[cfg(test)]
        {
            let hook = tests::take_pre_promote();
            let hook_ref = hook.as_deref();
            promote_recovered_pack(
                staged,
                parent,
                name,
                &rel,
                &chosen.name,
                replace_verified_id,
                PublishOptions {
                    on_pre_promote: hook_ref,
                    ..PublishOptions::DURABLE
                },
            )?;
        }
        #[cfg(not(test))]
        promote_recovered_pack(
            staged,
            parent,
            name,
            &rel,
            &chosen.name,
            replace_verified_id,
            PublishOptions::DURABLE,
        )?;
        crate::seam::pause_point("gc:recovery-target-published");
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    sync_reused_targets(authority, &reused_parents)?;
    let mut salvaged_packs = Vec::new();
    for plan in salvage_plan {
        salvaged_packs.push(salvage_pack(authority, plan, now)?);
    }
    if !finished_packs.is_empty() || !finished_loose.is_empty() {
        reconcile_finished_swept(authority, pending, &finished_packs, &finished_loose, now)?;
    }
    Ok(salvaged_packs)
}

/// Write `checkpoint-gc-swept` (`present: true`) rows for objects whose
/// removal transition finished (replaced by a 0-byte marker) before the interrupted
/// run recorded them in `swept.jsonl` and that are no longer present on disk.
/// Idempotent across repeated crashes and never claims an object that is still
/// present (for example in another restored pack or a fresh save).
fn reconcile_finished_swept(
    authority: &PlatformRootedDir,
    pending: &[PendingRun],
    finished_packs: &std::collections::BTreeMap<usize, std::collections::BTreeSet<String>>,
    finished_loose: &std::collections::BTreeMap<
        usize,
        std::collections::BTreeSet<(String, String)>,
    >,
    now: f64,
) -> Result<(), CheckpointError> {
    let needs_packs = !finished_packs.is_empty()
        || finished_loose
            .values()
            .any(|items| items.iter().any(|(kind, _)| kind == "blob"));
    let present_packed = if needs_packs {
        present_packed_hashes(authority)?
    } else {
        std::collections::HashSet::new()
    };
    let at = iso_ms_utc(now as i64);
    let mut run_indices: std::collections::BTreeSet<usize> = Default::default();
    run_indices.extend(finished_packs.keys().copied());
    run_indices.extend(finished_loose.keys().copied());

    for run_index in run_indices {
        let run = &pending[run_index];
        let mut decision_bytes: std::collections::HashMap<(&str, &str), JsonValue> =
            Default::default();
        for decision in &run.decisions {
            if decision.get("verdict").and_then(JsonValue::as_str) != Some("collectable") {
                continue;
            }
            let (Some(kind), Some(id)) = (
                decision.get("kind").and_then(JsonValue::as_str),
                decision.get("id").and_then(JsonValue::as_str),
            ) else {
                continue;
            };
            let bytes = decision.get("bytes").cloned().unwrap_or(JsonValue::Int(0));
            decision_bytes.insert((kind, id), bytes);
        }

        let mut candidates: std::collections::BTreeSet<(String, String)> = Default::default();
        if let Some(ids) = finished_packs.get(&run_index) {
            for id in ids {
                if decision_bytes.contains_key(&("blob", id.as_str())) {
                    candidates.insert(("blob".to_string(), id.clone()));
                }
            }
        }
        if let Some(items) = finished_loose.get(&run_index) {
            for (kind, id) in items {
                if decision_bytes.contains_key(&(kind.as_str(), id.as_str())) {
                    candidates.insert((kind.clone(), id.clone()));
                }
            }
        }
        if candidates.is_empty() {
            continue;
        }

        let progress_rel = format!("gc/{}/swept.jsonl", run.run);
        let existing_bytes = authority
            .read_file_bounded(&progress_rel, RECEIPT_BUDGET)?
            .unwrap_or_default();
        let swept = parse_pending_swept_rows(&existing_bytes, &progress_rel)?;
        let mut already_swept: std::collections::HashSet<(String, String)> = Default::default();
        for object in &swept.rows {
            if object.get("present") == Some(&JsonValue::Bool(true)) {
                if let (Some(kind), Some(id)) = (
                    object.get("kind").and_then(JsonValue::as_str),
                    object.get("id").and_then(JsonValue::as_str),
                ) {
                    already_swept.insert((kind.to_string(), id.to_string()));
                }
            }
        }

        let mut added = Vec::new();
        for (kind, id) in candidates {
            if already_swept.contains(&(kind.clone(), id.clone())) {
                continue;
            }
            if let Some(rel) = canonical_rel(&kind, &id) {
                if authority.metadata(&rel)?.is_some() {
                    continue;
                }
            }
            if kind == "blob"
                && checkpoint_cas::pack::raw_from_hex(&id)
                    .is_some_and(|raw| present_packed.contains(&raw))
            {
                continue;
            }
            let bytes = decision_bytes
                .get(&(kind.as_str(), id.as_str()))
                .cloned()
                .unwrap_or(JsonValue::Int(0));
            let row = JsonValue::Object(JsonObject::from([
                ("record_type", JsonValue::from("checkpoint-gc-swept")),
                ("run", JsonValue::from(run.run.as_str())),
                ("kind", JsonValue::from(kind.as_str())),
                ("id", JsonValue::from(id.as_str())),
                ("bytes", bytes),
                ("present", JsonValue::Bool(true)),
                ("at", JsonValue::from(at.as_str())),
            ]));
            added.extend(line(row)?);
        }
        if !swept.torn_tail && added.is_empty() {
            continue;
        }
        let mut rebuilt = Vec::with_capacity(
            swept
                .intact_lines
                .iter()
                .map(|line| line.len() + 1)
                .sum::<usize>()
                + added.len(),
        );
        for intact in &swept.intact_lines {
            rebuilt.extend_from_slice(intact.as_bytes());
            rebuilt.push(b'\n');
        }
        rebuilt.extend(added);
        authority.durable_write(&progress_rel, &rebuilt, PublishOptions::DURABLE)?;
    }
    Ok(())
}

/// Every object hash held by the packs currently present in `objects/pack/`.
fn present_packed_hashes(
    authority: &PlatformRootedDir,
) -> Result<std::collections::HashSet<checkpoint_cas::pack::RawHash>, CheckpointError> {
    let mut present = std::collections::HashSet::new();
    let dir = checkpoint_cas::pack::PACK_DIR;
    let Some(entries) = authority.read_dir_bounded(dir, ByteBudget::DIR_ENTRIES)? else {
        return Ok(present);
    };
    for entry in entries {
        let name = entry.name.to_str().ok_or_else(|| {
            refusal(
                "gc/cannot-assess",
                "objects/pack contains a non-UTF-8 entry during recovery",
                JsonObject::from([("path", JsonValue::from(dir))]),
            )
        })?;
        let rel = format!("{dir}/{name}");
        let Some(stem) = checkpoint_cas::pack::pack_stem(name) else {
            return Err(refusal(
                "gc/cannot-assess",
                "objects/pack contains an unrecognized entry during recovery",
                JsonObject::from([("path", JsonValue::from(rel))]),
            ));
        };
        let Some(kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
            continue;
        };
        if kind != EntryKind::File {
            return Err(refusal(
                "gc/cannot-assess",
                "objects/pack contains a non-regular entry during recovery",
                JsonObject::from([("path", JsonValue::from(rel))]),
            ));
        }
        let Some(file) = authority.open_regular_file(&rel)? else {
            continue;
        };
        let pack =
            checkpoint_cas::pack::PackFile::open(stem.to_string(), file).map_err(|error| {
                refusal(
                    "gc/cannot-assess",
                    format!("objects/pack entry could not be read during recovery: {error}"),
                    JsonObject::from([("path", JsonValue::from(rel))]),
                )
            })?;
        for row in &pack.index.entries {
            present.insert(row.hash);
        }
    }
    Ok(present)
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut reused_parents = std::collections::BTreeSet::new();
    for (copy, entry) in &plan.salvage {
        let id = checkpoint_cas::pack::hex_from_raw(&entry.hash);
        let parent = format!("objects/{}", &id[..2]);
        let rel = format!("{parent}/{id}");
        salvaged.push(JsonValue::from(id.as_str()));
        if authority.metadata(&rel)?.is_some() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            reused_parents.insert(parent);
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
        // Let promote_noreplace create missing shard directories so it syncs
        // their parent at mkdir time before renaming the salvaged file in.
        match authority
            .stage_publication("tmp", "gc-salvage", &bytes, PublishOptions::DURABLE)?
            .promote_noreplace(&parent, &id, PublishOptions::DURABLE)
        {
            Ok(_) => {}
            // Filled meanwhile: the address names the content, but its
            // destination directory and staging parent may still need syncing.
            Err(error) if is_already_exists_code(error.code) => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                reused_parents.insert(parent);
            }
            Err(error) => return Err(error),
        }
        crate::seam::pause_point("gc:recovery-target-published");
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    sync_reused_targets(authority, &reused_parents)?;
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
    pack.verify_body().is_ok()
}

/// The bytes of one entry when it keeps what its index row commits to: the
/// entry header the row implies, and bytes that hash to the entry's address.
fn entry_bytes_verified(
    pack: &checkpoint_cas::pack::PackFile,
    entry: &checkpoint_cas::pack::IndexEntry,
) -> Option<Vec<u8>> {
    pack.verify_entry_bytes(entry).ok()
}

/// Confirm directory durability for canonical targets already visible from an
/// interrupted recovery attempt (or concurrent publish): sync each destination
/// directory and `tmp/` (plus destination ancestors on macOS, where promotions
/// sync ancestors after rename rather than at mkdir time).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sync_reused_targets(
    authority: &PlatformRootedDir,
    parents: &std::collections::BTreeSet<String>,
) -> Result<(), CheckpointError> {
    if parents.is_empty() {
        return Ok(());
    }
    for parent in parents {
        authority.sync_directory(parent)?;
        #[cfg(target_os = "macos")]
        authority.sync_ancestor_directories(parent)?;
    }
    authority.sync_directory_if_present("tmp")?;
    Ok(())
}

pub(super) fn is_already_exists_code(code: &str) -> bool {
    matches!(
        code,
        "EEXIST" | "AlreadyExists" | "ERROR_FILE_EXISTS" | "ERROR_ALREADY_EXISTS"
    )
}

fn is_not_found_error(error: &CheckpointError) -> bool {
    error.kind == checkpoint_format::ErrorKind::Io
        && matches!(error.code, "ENOENT" | "NotFound" | "ERROR_FILE_NOT_FOUND")
}

/// True if at least one expected transition in `removals_rel` is a 0-byte
/// regular file (meaning a marker swap succeeded and may have crashed before
/// unlinking the swapped-out `marker-*.tmp` name).
fn has_finished_expected_transition(
    authority: &PlatformRootedDir,
    removals_rel: &str,
    expected: &std::collections::BTreeSet<String>,
) -> Result<bool, CheckpointError> {
    for name in expected {
        let rel = format!("{removals_rel}/{name}");
        if let Some(meta) = authority.metadata(&rel)? {
            if meta.kind == EntryKind::File && meta.len == 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn promote_recovered_pack(
    staged: checkpoint_fs::StagedPublication<'_, checkpoint_fs::PlatformDir>,
    parent: &str,
    name: &str,
    rel: &str,
    pack_name: &str,
    replace_verified_id: Option<checkpoint_fs::FileId>,
    options: PublishOptions<'_>,
) -> Result<(), CheckpointError> {
    let map_exists = |error: CheckpointError| {
        if is_already_exists_code(error.code) {
            refusal(
                "gc/cannot-assess",
                "the canonical address was recreated during atomic GC recovery",
                JsonObject::from([("path", JsonValue::from(rel))]),
            )
        } else {
            error
        }
    };
    if let Some(verified_id) = replace_verified_id {
        match staged.promote_replace_verified(parent, name, verified_id, options) {
            Ok(_) => Ok(()),
            Err((error, staged)) if error.code == "fs/file-identity-changed" => {
                staged.discard();
                Err(crate::publish::refuse_existing_pack_identity(
                    rel,
                    pack_name,
                    "existing pack entry changed identity before recovery replacement",
                ))
            }
            Err((error, staged)) if is_not_found_error(&error) => staged
                .promote_noreplace(parent, name, PublishOptions::DURABLE)
                .map(|_| ())
                .map_err(map_exists),
            Err((error, staged)) => {
                staged.discard();
                Err(error)
            }
        }
    } else {
        staged
            .promote_noreplace(parent, name, options)
            .map(|_| ())
            .map_err(map_exists)
    }
}

#[cfg(test)]
mod tests;
