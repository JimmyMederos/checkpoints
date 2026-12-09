//! Phases 2 and 3 — the RESCUE and the DURABLE INTENT. Nothing below this
//! line may run before the rescue exists, and the intent is written BEFORE
//! anything is unlinked.

use std::collections::HashSet;

use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_fs::EntryKind;

use super::admission::{VerifiedFresh, WitnessedRescue};
use super::{now_iso, refuse, RestoreContext, Site};
use crate::announce::{Announcement, ManifestEntry};
use crate::describe::{Lineage, RescueNote, RestoreIntent, RestorePhase};
use crate::restore_names::NameResolver;
use crate::RescueSink;

/// Phase 2 — RESCUE FIRST. Nothing below this line may run before it. Every
/// run takes its own: a run that carried an earlier process's rescue could
/// not say what is in it, and deleted files edited since with nothing
/// holding them (docs/HAZARDS.md H133).
pub(crate) fn phase_rescue<S: RescueSink>(
    site: &Site<'_>,
    announcement: &Announcement,
    names: &mut NameResolver<'_>,
    rescue: Option<&S>,
) -> Result<WitnessedRescue, CheckpointError> {
    // Preflight already refused a rescue-less destructive run; restated
    // for the type system (never unreachable! in a safety path).
    let Some(rescue) = rescue else {
        return Err(refuse(
            "restore/no-rescue",
            "a destructive restore requires a rescue sink; the pre-restore tree is captured before anything is unlinked and that is not optional",
            JsonObject::new(),
        ));
    };
    // Check the path before capture. The walk itself uses the held root.
    site.authority.revalidate_binding().map_err(|e| {
        refuse(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    checkpoint_format::seam::pause_point("restore:root-checked-before-rescue");
    names.clear();
    let case_insensitive_non_apfs =
        site.apfs.is_none() && site.authority.name_semantics().is_proven_case_insensitive();
    let bindings = if site.apfs.is_none() {
        non_apfs_required_rescue_paths(names, &site.plan.entries, site.skipped_writes)?
    } else {
        Vec::new()
    };
    let coverage_paths = if site.apfs.is_none() {
        non_apfs_coverage_paths(site, announcement, names)?
    } else {
        Vec::new()
    };
    let mut extra_required_paths: Vec<_> = bindings
        .iter()
        .map(|(_, on_disk)| on_disk.clone())
        .collect();
    extra_required_paths.sort_unstable();
    extra_required_paths.dedup();
    let required: Vec<&str> = match site.apfs {
        Some(bindings) => bindings.required_rescue_paths(),
        None => extra_required_paths.iter().map(String::as_str).collect(),
    };
    let r = rescue.capture_from_authority(site.authority, &required)?;
    let (rescue_ref, rescue_head, rescue_id) = (r.ref_, r.head, r.id);
    if rescue_ref.is_empty() {
        return Err(refuse(
            "restore/rescue-failed",
            "the rescue capture produced no reference; refusing to delete anything without one",
            JsonObject::new(),
        ));
    }
    // A directory that held nothing has nothing a restore could lose, and
    // every path in it is "created after the rescue".
    let digests = match r.digests {
        Some(digests) => digests.with_case_folding(case_insensitive_non_apfs),
        None if rescue_ref == crate::NOTHING_TO_RESCUE => {
            crate::RescueDigests::empty().with_case_folding(case_insensitive_non_apfs)
        }
        // The sink took a copy but cannot say what is in it. The restore
        // would have to delete and replace on trust: it does not start.
        None => {
            return Err(refuse(
                "restore/rescue-unverifiable",
                format!(
                    "the rescue ({rescue_ref}) cannot say what it holds, so the restore cannot check that \
                     a file is in it before deleting or replacing the file. Nothing was changed"
                ),
                JsonObject::new(),
            ));
        }
    };
    let digests = digests.with_resolved_names(bindings);
    Ok(WitnessedRescue {
        ref_: rescue_ref,
        head: rescue_head,
        id: rescue_id,
        digests,
        extra_required_paths,
        coverage_paths,
    })
}

/// Pre-existing files and symlinks off APFS that this restore will delete or
/// replace. Collected before capture so pre-intent coverage refuses before any
/// mutation, while late arrivals after capture stay for the last-look check.
fn non_apfs_coverage_paths(
    site: &Site<'_>,
    announcement: &Announcement,
    names: &mut NameResolver<'_>,
) -> Result<Vec<String>, CheckpointError> {
    let mut raw: Vec<&str> = announcement
        .deletes
        .iter()
        .map(|row| row.path.as_str())
        .chain(announcement.overwrites.iter().map(|row| row.path.as_str()))
        .chain(announcement.relinks.iter().map(String::as_str))
        .collect();
    if site.rewrite_files {
        raw.extend(
            site.plan
                .entries
                .iter()
                .map(ManifestEntry::path)
                .filter(|path| !site.skipped_writes.contains(path)),
        );
    }
    raw.sort_unstable();
    raw.dedup();
    let mut paths = Vec::new();
    for rel in raw {
        let resolved = names.resolve(rel)?;
        let exists = match resolved.kind {
            Some(kind) => matches!(kind, EntryKind::File | EntryKind::Symlink),
            None => match site.rooted.metadata(&resolved.path) {
                Ok(Some(meta)) => matches!(meta.kind, EntryKind::File | EntryKind::Symlink),
                Ok(None) => false,
                Err(error) if error.code == "fs/type-mismatch" => false,
                Err(error) => return Err(error),
            },
        };
        if exists {
            paths.push(resolved.path);
        }
    }
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

/// Verify every pre-existing delete/overwrite target was captured by the rescue
/// BEFORE `restore-intent.json` is written or any tree entry is touched.
pub(crate) fn verify_pre_intent_coverage(
    site: &Site<'_>,
    witnessed: &WitnessedRescue,
    supersede: Option<&RestoreIntent>,
) -> Result<(), CheckpointError> {
    let prior = supersede.map(|p| (p, site.control_dir));
    let ci = site.authority.name_semantics().case_insensitive;
    let apfs = site.authority.apfs_names();
    let exact_paths: Vec<&str> = match site.apfs {
        Some(bindings) => bindings.required_rescue_paths(),
        None => witnessed
            .extra_required_paths
            .iter()
            .map(String::as_str)
            .collect(),
    };
    for path in exact_paths {
        if witnessed.digests.get_exact(path).is_none() {
            return Err(super::rescue_check::pre_intent_missing(
                &witnessed.digests,
                path,
                ci,
                apfs,
                prior,
            ));
        }
    }
    if site.apfs.is_none() {
        for path in &witnessed.coverage_paths {
            if witnessed.digests.get(path).is_none() {
                return Err(super::rescue_check::pre_intent_missing(
                    &witnessed.digests,
                    path,
                    ci,
                    apfs,
                    prior,
                ));
            }
        }
    }
    Ok(())
}

/// Rescue every existing writable leaf reached through a folding directory,
/// including a leaf behind an ignore rule. Use the witnessed spelling for
/// capture and for digest lookup, even if the root itself is case-sensitive.
fn non_apfs_required_rescue_paths(
    names: &mut NameResolver<'_>,
    entries: &[ManifestEntry],
    skipped_writes: &HashSet<&str>,
) -> Result<Vec<(String, String)>, CheckpointError> {
    let mut paths = Vec::new();
    for entry in entries {
        let rel = entry.path();
        if skipped_writes.contains(rel) {
            continue;
        }
        let existing = names.resolve(rel)?;
        if existing.folded && matches!(existing.kind, Some(EntryKind::File | EntryKind::Symlink)) {
            paths.push((rel.to_string(), existing.path));
        }
    }
    Ok(paths)
}

/// Phase 3 — durable evidence, minted bound to this run's own confirmation
/// receipt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mint_intent(
    verified: &VerifiedFresh<'_>,
    authority: &crate::LiveTreeAuthority,
    plan: &super::RestorePlan,
    apfs: Option<&super::apfs::Bindings>,
    names: &mut NameResolver<'_>,
    rescue: &RescueNote,
    announcement: &Announcement,
    assessment: &crate::announce::Assessment,
    ctx: &RestoreContext,
) -> Result<RestoreIntent, CheckpointError> {
    let root_id = authority.identity_summary();
    let intent = {
        {
            let token = verified.token;
            // WHERE THIS RESTORE CAME FROM. A first run records what it is for
            // and the rescue it just took. A run that SUPERSEDES an interrupted
            // record keeps that record's origin: its target, its ORIGINAL
            // rescue (the one `--abort` goes back to, however many passes
            // follow) and every rescue taken since, and adds the rescue this
            // pass just took.
            let (rescue_ref, rescue_head, lineage) = match &ctx.supersede {
                Some(prior) => {
                    let Some(mut lineage) = prior.lineage.clone() else {
                        return Err(refuse(
                            "restore/no-lineage",
                            "the interrupted record does not say what the restore was for, so it cannot be superseded",
                            JsonObject::new(),
                        ));
                    };
                    lineage.attempt += 1;
                    lineage.resolved_planned_paths = true;
                    if rescue.rescue_ref != crate::NOTHING_TO_RESCUE {
                        lineage.later_rescues.push(rescue.clone());
                    }
                    (
                        prior.rescue_ref.clone(),
                        prior.rescue_head.clone(),
                        Some(lineage),
                    )
                }
                None => (
                    rescue.rescue_ref.clone(),
                    rescue.rescue_head.clone(),
                    ctx.target.clone().map(|target| Lineage {
                        target,
                        rescue_id: rescue.rescue_id.clone(),
                        later_rescues: Vec::new(),
                        attempt: 1,
                        durability_unconfirmed: false,
                        durability_dirs: None,
                        resolved_planned_paths: true,
                    }),
                ),
            };
            // A scoped abort may use the recorded write paths as delete
            // candidates. Do not include manifest rows blocked by a floor
            // or another boundary.
            let skipped_writes = if ctx.target.as_ref().is_some_and(|target| {
                target.scope.is_some() && target.verb != crate::describe::VERB_TAKE
            }) {
                plan.skipped_writes()
            } else {
                Default::default()
            };
            let (planned_deletes, planned_writes) =
                resolved_intent_paths(plan, apfs, names, &skipped_writes)?;
            RestoreIntent {
                phase: RestorePhase::Rescued,
                root: authority.root_real().to_string_lossy().to_string(),
                root_id: root_id.clone(),
                rescue_ref,
                rescue_head,
                announced: crate::describe::AnnouncedTotals {
                    count: announcement.count(),
                    total_bytes: announcement.total_bytes(),
                    overwrite_count: announcement.overwrite_count(),
                    overwrite_bytes: announcement.overwrite_bytes(),
                },
                confirmed_unusual: token.confirmed_unusual,
                unusual_reasons: assessment.reasons.iter().map(|(c, _)| c.clone()).collect(),
                planned_deletes,
                planned_writes,
                plan_digest: Some(token.plan_digest.clone()),
                started_at: now_iso(),
                finished_at: None,
                lineage,
            }
        }
    };
    Ok(intent)
}

fn resolved_intent_paths(
    plan: &super::RestorePlan,
    apfs: Option<&super::apfs::Bindings>,
    names: &mut NameResolver<'_>,
    excluded_writes: &HashSet<&str>,
) -> Result<(Vec<String>, Vec<String>), CheckpointError> {
    if let Some(bindings) = apfs {
        let deletes = plan
            .delete_paths
            .iter()
            .map(|path| bindings.delete_spelling(path).to_string())
            .collect();
        let writes = plan
            .entries
            .iter()
            .map(ManifestEntry::path)
            .filter(|path| !excluded_writes.contains(path))
            .map(|path| bindings.write_spelling(path).to_string())
            .collect();
        return Ok((deletes, writes));
    }
    let all_skipped = plan.skipped_writes();
    let mut deletes = Vec::with_capacity(plan.delete_paths.len());
    for path in &plan.delete_paths {
        deletes.push(names.resolve(path)?.path);
    }
    let doomed: HashSet<&str> = deletes.iter().map(String::as_str).collect();
    let mut writes = Vec::with_capacity(plan.entries.len());
    for path in plan
        .entries
        .iter()
        .map(ManifestEntry::path)
        .filter(|path| !excluded_writes.contains(path))
    {
        if all_skipped.contains(path) {
            writes.push(path.to_string());
        } else {
            writes.push(names.resolve_for_write(path, &doomed)?.path);
        }
    }
    Ok((deletes, writes))
}

impl crate::RescueIdentityBudget {
    /// Placeholders whose encoded lengths cover the longest possible values.
    /// The nullable fields reserve at least the width of `null`, and the
    /// reference stands for a real rescue (the largest lineage adds a note).
    pub(super) fn largest_note(self) -> RescueNote {
        let placeholder = |width: usize, minimum: usize| {
            let limit = checkpoint_fs::ByteBudget::RESTORE_INTENT.bytes as usize;
            "x".repeat(width.clamp(minimum, limit) - 2)
        };
        RescueNote {
            rescue_ref: placeholder(self.reference, 3),
            rescue_head: Some(placeholder(self.head, 4)),
            rescue_id: Some(placeholder(self.id, 4)),
        }
    }

    pub(super) fn check_note(self, note: &RescueNote) -> Result<(), CheckpointError> {
        let encoded_len = |value: Option<&str>| {
            let json = value.map_or(
                checkpoint_format::JsonValue::Null,
                checkpoint_format::JsonValue::from,
            );
            checkpoint_format::stringify_json(&json).map(|text| text.len())
        };
        for (field, value, limit) in [
            (
                "rescue_ref",
                Some(note.rescue_ref.as_str()),
                self.reference.max(3),
            ),
            ("rescue_head", note.rescue_head.as_deref(), self.head.max(4)),
            ("rescue_id", note.rescue_id.as_deref(), self.id.max(4)),
        ] {
            if encoded_len(value)? > limit {
                return Err(refuse(
                    "restore/rescue-identity-out-of-budget",
                    format!(
                        "the rescue sink returned {field} larger than its declared intent bound"
                    ),
                    JsonObject::from([("field", checkpoint_format::JsonValue::from(field))]),
                ));
            }
        }
        Ok(())
    }
}

/// Say, on a failure that came after the rescue was taken, where the rescue is.
/// The message gains one sentence and the detail gains `rescue_ref` and
/// `rescue_head`; nothing else about the error changes. A directory that held
/// nothing has no rescue, and says nothing.
pub(super) fn name_the_rescue(
    mut error: CheckpointError,
    witnessed: &super::admission::WitnessedRescue,
    superseding: bool,
) -> CheckpointError {
    if witnessed.ref_ == crate::NOTHING_TO_RESCUE || witnessed.ref_.is_empty() {
        return error;
    }
    let head = witnessed.head.as_deref().filter(|h| !h.is_empty());
    let saved = match head {
        Some(head) => format!("head \"{head}\" (checkpoint {})", witnessed.ref_),
        None => format!("checkpoint {}", witnessed.ref_),
    };
    let kept = if superseding {
        " It is kept, and listed in the interrupted-restore record, so `--abort` still goes back \
         to the tree before the first restore."
    } else {
        ""
    };
    // The error's own sentence may or may not end with a full stop.
    let said = error.message.trim_end();
    let stop = if said.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    error.message = format!(
        "{said}{stop} This attempt had already saved the tree as it was just before it began on {saved}.{kept}"
    );
    error.detail.set(
        "rescue_ref",
        checkpoint_format::JsonValue::from(witnessed.ref_.as_str()),
    );
    if let Some(head) = head {
        error
            .detail
            .set("rescue_head", checkpoint_format::JsonValue::from(head));
    }
    error
}

#[cfg(test)]
mod name_the_rescue_tests {
    use super::*;

    fn rescued() -> super::super::admission::WitnessedRescue {
        super::super::admission::WitnessedRescue {
            ref_: "pre-load-1022@abcd1234".to_string(),
            head: Some("pre-load-1022".to_string()),
            id: None,
            digests: crate::RescueDigests::empty(),
            extra_required_paths: Vec::new(),
            coverage_paths: Vec::new(),
        }
    }

    fn error(message: &str) -> CheckpointError {
        checkpoint_format::error::refusal("restore/test", message, JsonObject::new())
    }

    /// PR #4 review 2, item 4: a sentence that does not end in a full stop got
    /// "...carries on This attempt..." glued on.
    #[test]
    fn the_added_sentence_starts_a_new_sentence() {
        for message in ["it stops here", "it stops here.", "it stops here. "] {
            let said = name_the_rescue(error(message), &rescued(), false).message;
            assert!(
                said.starts_with("it stops here. This attempt had already saved the tree"),
                "{message:?} -> {said:?}"
            );
            assert!(!said.contains(".."), "{said:?}");
            assert!(
                said.contains("head \"pre-load-1022\" (checkpoint pre-load-1022@abcd1234)"),
                "{said:?}"
            );
        }
        let said = name_the_rescue(error("why?"), &rescued(), true).message;
        assert!(said.starts_with("why? This attempt"), "{said:?}");
        assert!(said.contains("`--abort` still goes back"), "{said:?}");
    }

    #[test]
    fn nothing_to_rescue_says_nothing() {
        let mut none = rescued();
        none.ref_ = crate::NOTHING_TO_RESCUE.to_string();
        assert_eq!(
            name_the_rescue(error("it stops here"), &none, false).message,
            "it stops here"
        );
    }
}

#[cfg(test)]
mod non_apfs_required_tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use checkpoint_capture::payload::MemorySink;
    use checkpoint_capture::{CaptureRequest, IgnoreSet};
    use checkpoint_format::{sha256_hex, JsonValue};
    use checkpoint_fs::{NameSemantics, PlatformRootedDir};

    use super::{non_apfs_required_rescue_paths, NameResolver};
    use crate::announce::ManifestEntry;
    use crate::{LiveTreeAuthority, RescueDigests};
    // Only the executor test below, which does not run on macOS (APFS).
    #[cfg(not(target_os = "macos"))]
    use {
        crate::announce::DEFAULT_DELETE_THRESHOLDS,
        crate::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan},
        crate::{RescueRef, RescueSink},
        checkpoint_format::CheckpointError,
    };

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> Scratch {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-required-rescue-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write_entry(path: &str, bytes: &[u8]) -> ManifestEntry {
        ManifestEntry::File {
            path: path.to_string(),
            digest: sha256_hex(bytes),
            size: bytes.len() as u64,
            mode: None,
        }
    }

    fn non_apfs_ci_authority(root: &Path) -> LiveTreeAuthority {
        let rooted = PlatformRootedDir::open(root).unwrap();
        let authority = LiveTreeAuthority::from_rooted(rooted, root).unwrap();
        LiveTreeAuthority {
            names: NameSemantics {
                case_insensitive: true,
                ..authority.names
            },
            per_dir_casefold: false,
            apfs_names: None,
            native_apfs: false,
            ..authority
        }
    }

    fn write_rel(root: &Path, rel: &str, bytes: &[u8]) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, bytes).unwrap();
    }

    #[test]
    fn non_apfs_required_rescue_paths_resolves_on_disk_leaves_without_following_links() {
        let dir = scratch("resolve");
        let root = dir.0.join("tree");
        let outside = dir.0.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write_rel(&outside, "x", b"outside-secret");

        write_rel(&root, "build/x", b"local-precious");
        write_rel(&root, "build/sibling.txt", b"ignored-sibling");
        write_rel(&root, "build/sub/Y", b"deep-folded");
        write_rel(&root, "foo.tmp", b"leaf-folded");
        write_rel(&root, "exact.txt", b"exact");
        write_rel(&root, "a_dir/child", b"inside-dir");
        write_rel(&root, "a_file", b"file-at-parent");
        write_rel(&root, "skipped/file", b"boundary");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("sym_dir")).unwrap();
            std::os::unix::fs::symlink("exact.txt", root.join("a_link")).unwrap();
        }

        let entries = vec![
            write_entry("build/x", b"ckpt"),
            write_entry("build/sub/Y", b"ckpt"),
            write_entry("foo.tmp", b"ckpt"),
            write_entry("exact.txt", b"ckpt"),
            write_entry("a_dir", b"ckpt"),
            write_entry("a_file/child", b"ckpt"),
            write_entry("sym_dir/x", b"ckpt"),
            write_entry("a_link", b"ckpt"),
            write_entry("absent/file", b"ckpt"),
            write_entry("skipped/file", b"ckpt"),
        ];
        let skipped = HashSet::from(["skipped/file"]);
        let authority = non_apfs_ci_authority(&root);
        let required =
            non_apfs_required_rescue_paths(&mut NameResolver::new(&authority), &entries, &skipped)
                .unwrap();

        let mut expected = vec![
            "build/sub/Y".to_string(),
            "build/x".to_string(),
            "exact.txt".to_string(),
            "foo.tmp".to_string(),
        ];
        #[cfg(unix)]
        expected.push("a_link".to_string());
        expected.sort();
        let mut actual: Vec<_> = required.into_iter().map(|(_, path)| path).collect();
        actual.sort();
        assert_eq!(actual, expected);

        // Also works when listings report DT_UNKNOWN (EntryKind::Unknown).
        let required_dt_unknown = {
            let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
            non_apfs_required_rescue_paths(&mut NameResolver::new(&authority), &entries, &skipped)
                .unwrap()
        };
        let mut actual: Vec<_> = required_dt_unknown
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        actual.sort();
        assert_eq!(actual, expected);
    }

    #[test]
    fn required_leaves_do_not_expand_the_rescue_selection() {
        let dir = scratch("capture");
        let root = dir.0.join("tree");
        write_rel(&root, ".ckptignore", b"build/\n*.tmp\n");
        write_rel(&root, "build/x", b"local-precious");
        write_rel(&root, "build/sibling.txt", b"ignored-sibling");
        write_rel(&root, "foo.tmp", b"local-tmp");
        write_rel(&root, "other.tmp", b"ignored-tmp");
        write_rel(&root, "keep.txt", b"kept");

        let authority = non_apfs_ci_authority(&root);
        let entries = vec![
            write_entry("build/x", b"from-checkpoint"),
            write_entry("foo.tmp", b"from-checkpoint"),
            write_entry("keep.txt", b"from-checkpoint"),
        ];
        let required = non_apfs_required_rescue_paths(
            &mut NameResolver::new(&authority),
            &entries,
            &HashSet::new(),
        )
        .unwrap();
        let req_refs: Vec<&str> = required.iter().map(|(_, path)| path.as_str()).collect();
        assert_eq!(req_refs, ["build/x", "foo.tmp", "keep.txt"]);

        let selectors = vec!["build".to_string(), "foo.tmp".to_string()];
        let request = CaptureRequest {
            ignore: Some(IgnoreSet::from_text("build/\n*.tmp\n")),
            scope_selectors: Some(selectors.clone()),
            ..CaptureRequest::default()
        };
        let mut sink = MemorySink::default();
        let outcome = authority
            .capture_rescue_files(request, &req_refs, &mut sink)
            .unwrap();
        let digests = RescueDigests::from_payload_for(&outcome.payload, true);

        // The required leaves bypass ignore only inside the selection.
        assert!(digests.get("Build/x").is_some());
        assert!(digests.get("build/x").is_some());
        assert!(digests.get("Foo.TMP").is_some());
        assert!(digests.get("keep.txt").is_none());
        assert_eq!(
            crate::manifest::TreeManifest::from_payload(&outcome.payload)
                .unwrap()
                .scope(),
            Some(selectors.as_slice())
        );
        // Ignored siblings were NOT pulled into the rescue.
        assert!(digests.get("build/sibling.txt").is_none());
        assert!(digests.get("other.tmp").is_none());
        // The original ignore patterns stay recorded verbatim in the rescue payload.
        let patterns: Vec<&str> = outcome
            .payload
            .as_object()
            .and_then(|o| o.get("ignore"))
            .and_then(JsonValue::as_object)
            .and_then(|o| o.get("patterns"))
            .and_then(JsonValue::as_array)
            .unwrap()
            .iter()
            .filter_map(JsonValue::as_str)
            .collect();
        assert_eq!(patterns, vec!["build/", "*.tmp"]);
    }

    #[test]
    fn folding_hints_without_a_case_insensitive_root_still_require_rescue() {
        let dir = scratch("uncertain");
        write_rel(&dir.0, "build/kept", b"local bytes");
        for names in [
            NameSemantics {
                uncertain: true,
                ..NameSemantics::default()
            },
            NameSemantics {
                may_fold_case: true,
                ..NameSemantics::default()
            },
        ] {
            let authority = LiveTreeAuthority {
                names,
                ..non_apfs_ci_authority(&dir.0)
            };
            let entries = [write_entry("build/kept", b"checkpoint bytes")];
            let required = non_apfs_required_rescue_paths(
                &mut NameResolver::new(&authority),
                &entries,
                &HashSet::new(),
            )
            .unwrap();
            assert_eq!(
                required,
                [(String::from("build/kept"), String::from("build/kept"))]
            );
            let mut sink = MemorySink::default();
            let outcome = authority
                .capture_rescue_files(
                    CaptureRequest {
                        ignore: Some(IgnoreSet::from_text("build/")),
                        scope_selectors: Some(vec!["build".into()]),
                        ..CaptureRequest::default()
                    },
                    &[&required[0].1],
                    &mut sink,
                )
                .unwrap();
            let digests = RescueDigests::from_payload_for(&outcome.payload, false);
            assert!(digests.get("build/kept").is_some());
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_apfs_execute_passes_required_leaves_to_sink_and_refuses_pre_intent_if_missed() {
        struct IgnoringSink;
        impl RescueSink for IgnoringSink {
            fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
                Ok(RescueRef {
                    ref_: "pre-restore@1".into(),
                    head: Some("pre-restore".into()),
                    id: None,
                    digests: Some(RescueDigests::scan(root)?),
                })
            }
        }

        struct HonoringSink {
            ignore: IgnoreSet,
        }
        impl RescueSink for HonoringSink {
            fn capture(&self, _root: &Path) -> Result<RescueRef, CheckpointError> {
                unreachable!("execute calls capture_from_authority")
            }

            fn capture_from_authority(
                &self,
                authority: &LiveTreeAuthority,
                required: &[&str],
            ) -> Result<RescueRef, CheckpointError> {
                let mut sink = MemorySink::default();
                let outcome = authority.capture_rescue_files(
                    CaptureRequest {
                        ignore: Some(self.ignore.clone()),
                        ..CaptureRequest::default()
                    },
                    required,
                    &mut sink,
                )?;
                let case_insensitive =
                    authority.apfs_names().is_none() && authority.name_semantics().case_insensitive;
                Ok(RescueRef {
                    ref_: "pre-restore@2".into(),
                    head: Some("pre-restore".into()),
                    id: None,
                    digests: Some(RescueDigests::from_payload_for(
                        &outcome.payload,
                        case_insensitive,
                    )),
                })
            }
        }

        let dir = scratch("execute-required");
        let tree = dir.0.join("tree");
        let store = dir.0.join("store");
        let control = store.join("restore");
        std::fs::create_dir_all(&control).unwrap();
        write_rel(&tree, ".ckptignore", b"build/\n");
        write_rel(&tree, "build/x", b"local-precious");
        write_rel(&tree, "build/sibling.txt", b"ignored-sibling");
        write_rel(&tree, "stray.txt", b"doomed");

        let restored = b"from-checkpoint";
        let digest = sha256_hex(restored);
        let shard = store.join("objects").join(&digest[..2]);
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(shard.join(&digest), restored).unwrap();
        let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store));

        // 1. A sink that ignores `required` skips `build/x`: executor refuses
        // pre-intent before deleting `stray.txt` or writing restore-intent.json.
        let authority = non_apfs_ci_authority(&tree);
        let plan = RestorePlan {
            delete_paths: vec!["stray.txt".into()],
            entries: vec![write_entry("build/x", restored)],
            source_tip: None,
            store_root_real: None,
            floor_paths: vec![],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![],
            root_override: None,
        };
        let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
        let err = execute_restore(
            &authority,
            &plan,
            &ExecuteArgs {
                control_dir: control.clone(),
                control: None,
                dry_run: false,
            },
            Some(&token),
            Some(&IgnoringSink),
            Some(&blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap_err();
        assert_eq!(err.code, "restore/changed-after-rescue", "{}", err.message);
        assert!(
            err.message
                .contains("the rescue did not capture \"build/x\"")
                && err.message.contains(".ckptignore")
                && err.message.contains("Nothing was changed"),
            "{}",
            err.message
        );
        assert_eq!(std::fs::read(tree.join("stray.txt")).unwrap(), b"doomed");
        assert_eq!(
            std::fs::read(tree.join("build/x")).unwrap(),
            b"local-precious"
        );
        assert!(!control.join("restore-intent.json").exists());

        // 2. A sink that honors `required` (like StoreRescue) captures `build/x`
        // even under `build/`, so restoring (or `--abort`ing) `build/x` completes
        // cleanly while leaving `build/sibling.txt` untouched.
        let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
        let outcome = execute_restore(
            &authority,
            &plan,
            &ExecuteArgs {
                control_dir: control.clone(),
                control: None,
                dry_run: false,
            },
            Some(&token),
            Some(&HonoringSink {
                ignore: IgnoreSet::from_text("build/\n"),
            }),
            Some(&blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap();
        assert_eq!(outcome.deleted, vec!["stray.txt"]);
        assert_eq!(outcome.written, vec!["build/x"]);
        assert_eq!(std::fs::read(tree.join("build/x")).unwrap(), restored);
        assert_eq!(
            std::fs::read(tree.join("build/sibling.txt")).unwrap(),
            b"ignored-sibling"
        );
        assert!(!tree.join("stray.txt").exists());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn case_sensitive_execute_refuses_pre_intent_before_writing_when_rescue_misses_an_overwrite() {
        struct EmptySink;
        impl RescueSink for EmptySink {
            fn capture(&self, _root: &Path) -> Result<RescueRef, CheckpointError> {
                Ok(RescueRef {
                    ref_: crate::NOTHING_TO_RESCUE.into(),
                    head: None,
                    id: None,
                    digests: Some(RescueDigests::empty()),
                })
            }
        }

        let dir = scratch("cs-pre-intent-coverage");
        let tree = dir.0.join("tree");
        let store = dir.0.join("store");
        let control = store.join("restore");
        std::fs::create_dir_all(&control).unwrap();
        write_rel(&tree, "dir/b.txt", b"existing target b");

        let restored_a = b"from-rescue-a";
        let restored_b = b"from-rescue-b";
        for bytes in [restored_a.as_slice(), restored_b.as_slice()] {
            let digest = sha256_hex(bytes);
            let shard = store.join("objects").join(&digest[..2]);
            std::fs::create_dir_all(&shard).unwrap();
            std::fs::write(shard.join(&digest), bytes).unwrap();
        }
        let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store));
        let rooted = PlatformRootedDir::open(&tree).unwrap();
        let authority = LiveTreeAuthority {
            names: NameSemantics::default(),
            apfs_names: None,
            native_apfs: false,
            ..LiveTreeAuthority::from_rooted(rooted, &tree).unwrap()
        };
        let plan = RestorePlan {
            delete_paths: vec![],
            entries: vec![
                write_entry("dir/a.txt", restored_a),
                write_entry("dir/b.txt", restored_b),
            ],
            source_tip: None,
            store_root_real: None,
            floor_paths: vec![],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![],
            root_override: None,
        };
        let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
        let err = execute_restore(
            &authority,
            &plan,
            &ExecuteArgs {
                control_dir: control.clone(),
                control: None,
                dry_run: false,
            },
            Some(&token),
            Some(&EmptySink),
            Some(&blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap_err();
        assert_eq!(err.code, "restore/changed-after-rescue", "{}", err.message);
        assert!(
            err.message.contains("Nothing was changed"),
            "expected pre-intent refusal, got: {}",
            err.message
        );
        assert!(
            !tree.join("dir/a.txt").exists(),
            "must not create dir/a.txt before proving rescue coverage of dir/b.txt"
        );
        assert_eq!(
            std::fs::read(tree.join("dir/b.txt")).unwrap(),
            b"existing target b"
        );
        assert!(
            !control.join("restore-intent.json").exists(),
            "must not write restore-intent.json when rescue missed dir/b.txt"
        );
    }
}
