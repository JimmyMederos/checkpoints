//! Preflight and restore interrupted GC transitions; never resume deletion.

use super::{pack_transition_rel, transition_rel, write_plain, PendingRun};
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
                let rel = format!("{removals_rel}/{name}");
                let Some(entry_kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
                    continue;
                };
                if entry_kind != EntryKind::File || !expected.contains(name) {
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
                let rel = format!("{removals_rel}/{name}");
                let Some(entry_kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
                    continue;
                };
                if entry_kind != EntryKind::File || !expected.contains(name) {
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut reused_parents = std::collections::BTreeSet::new();
    for (rel, candidates) in pack_candidates {
        if authority.metadata(&rel)?.is_some() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some((parent, _)) = rel.rsplit_once('/') {
                reused_parents.insert(parent.to_string());
            }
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
        // A pack's name is the hash of its index: the same name IS the same
        // content set, so an existing target needs nothing.
        if authority.metadata(&rel)?.is_some() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some((parent, _)) = rel.rsplit_once('/') {
                reused_parents.insert(parent.to_string());
            }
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    sync_reused_targets(authority, &reused_parents)?;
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
