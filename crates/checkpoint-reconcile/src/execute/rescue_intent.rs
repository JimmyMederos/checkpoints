//! Phases 2 and 3 — the RESCUE and the DURABLE INTENT. Nothing below this
//! line may run before the rescue exists, and the intent is written BEFORE
//! anything is unlinked.

use std::collections::{HashMap, HashSet};

use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, PlatformRootedDir};

use super::admission::{VerifiedFresh, WitnessedRescue};
use super::{now_iso, refuse, RestoreContext, Site};
use crate::announce::{Announcement, ManifestEntry};
use crate::describe::{Lineage, RescueNote, RestoreIntent, RestorePhase};
use crate::RescueSink;

/// Per-directory listing budget for the required-path walk: the same 1 Mi
/// entries the rescue capture and the APFS probe allow, so the walk never
/// refuses a directory the capture itself would read.
const LIST_BUDGET: ByteBudget = ByteBudget::custom("dir-entries", 1024 * 1024);

/// Phase 2 — RESCUE FIRST. Nothing below this line may run before it. Every
/// run takes its own: a run that carried an earlier process's rescue could
/// not say what is in it, and deleted files edited since with nothing
/// holding them (docs/HAZARDS.md H133).
pub(crate) fn phase_rescue<S: RescueSink>(
    site: &Site<'_>,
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
    let case_insensitive_non_apfs =
        site.apfs.is_none() && site.authority.name_semantics().case_insensitive;
    let non_apfs_rescue_bindings = if case_insensitive_non_apfs {
        non_apfs_rescue_bindings(site.rooted, &site.plan.entries, site.skipped_writes)?
    } else {
        Vec::new()
    };
    let required: Vec<&str> = match site.apfs {
        Some(bindings) => bindings.required_rescue_paths(),
        None => {
            let mut paths: Vec<_> = non_apfs_rescue_bindings
                .iter()
                .map(|(_, listed)| listed.as_str())
                .collect();
            paths.sort_unstable();
            paths.dedup();
            paths
        }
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
    Ok(WitnessedRescue {
        ref_: rescue_ref,
        head: rescue_head,
        id: rescue_id,
        digests,
        non_apfs_rescue_bindings,
    })
}

/// Recheck the captured spellings before recording intent or removing anything.
pub(super) fn recheck_non_apfs_rescue_bindings(
    site: &Site<'_>,
    witnessed: &WitnessedRescue,
    announcement: &Announcement,
    no_blocking_removals: bool,
    missing: impl Fn(&str) -> CheckpointError,
) -> Result<(), CheckpointError> {
    let reprobed = non_apfs_rescue_bindings(site.rooted, &site.plan.entries, site.skipped_writes)?;
    if reprobed != witnessed.non_apfs_rescue_bindings {
        return Err(refuse(
            "restore/changed-after-rescue",
            "the on-disk spellings of restore targets changed during the rescue. Nothing was changed",
            JsonObject::new(),
        ));
    }
    let planned_deletes: HashSet<_> = announcement
        .deletes
        .iter()
        .map(|row| row.path.as_str())
        .collect();
    let may_verify = planned_deletes.is_empty() && no_blocking_removals;
    let bindings: HashMap<_, _> = reprobed.into_iter().collect();
    for entry in &site.plan.entries {
        let requested = entry.path();
        let Some(listed) = bindings.get(requested).map(String::as_str) else {
            continue;
        };
        if witnessed.digests.selected_spelling(listed) != Some(listed) {
            return Err(missing(listed));
        }
        let selected = witnessed.digests.selected_spelling(requested);
        if selected == Some(listed) || planned_deletes.contains(listed) {
            continue;
        }
        // With no planned removals, a matching file can be verified
        // in place. Require no selected row so the effect-time guard
        // still refuses replacement if the bytes drift.
        if selected.is_some()
            || !may_verify
            || !matches!(entry, ManifestEntry::File { digest, .. }
                if super::write_pass::file_matches_in_place(site, requested, digest))
        {
            return Err(missing(requested));
        }
    }
    Ok(())
}

/// On-disk files and symlinks exposed to writable manifest entries on a
/// case-insensitive destination off APFS (Windows NTFS, Linux vfat/exFAT/SMB/
/// ntfs3/casefold ext4; docs/HAZARDS.md H179). Passing their on-disk spellings
/// as required rescue paths ensures the rescue walk descends into an ignored
/// directory such as `build/` to capture an existing `build/x` that a folded
/// write `Build/x` (or a later `--abort`) will open, while leaving ignored
/// siblings untouched and out of the rescue.
pub(super) fn non_apfs_rescue_bindings(
    rooted: &PlatformRootedDir,
    entries: &[ManifestEntry],
    skipped_writes: &HashSet<&str>,
) -> Result<Vec<(String, String)>, CheckpointError> {
    let mut paths = OnDiskPaths::new(rooted);
    let mut bindings = Vec::new();
    for entry in entries {
        let rel = entry.path();
        if skipped_writes.contains(rel) {
            continue;
        }
        if let Some((listed, EntryKind::File | EntryKind::Symlink)) = paths.resolve(rel)? {
            bindings.push((rel.to_string(), listed));
        }
    }
    Ok(bindings)
}

struct DirListing {
    entries: Vec<(String, EntryKind)>,
    exact: HashMap<String, usize>,
    folded: Option<HashMap<String, Vec<usize>>>,
}

impl DirListing {
    fn from_raw(raw: Vec<DirEntryInfo>) -> Self {
        let mut entries = Vec::with_capacity(raw.len());
        let mut exact = HashMap::with_capacity(raw.len());
        for item in raw {
            let Some(name) = item.name.to_str() else {
                continue;
            };
            let idx = entries.len();
            exact.insert(name.to_string(), idx);
            entries.push((name.to_string(), item.kind));
        }
        Self {
            entries,
            exact,
            folded: None,
        }
    }

    fn lookup(
        &mut self,
        rooted: &PlatformRootedDir,
        parent: &str,
        part: &str,
    ) -> Result<Option<(&str, EntryKind)>, CheckpointError> {
        if let Some(&idx) = self.exact.get(part) {
            let (name, kind) = &self.entries[idx];
            return Ok(Some((name.as_str(), *kind)));
        }
        let folded = self.folded.get_or_insert_with(|| {
            let mut map: HashMap<String, Vec<usize>> = HashMap::with_capacity(self.entries.len());
            for (idx, (name, _)) in self.entries.iter().enumerate() {
                map.entry(fold_for_ntfs(name)).or_default().push(idx);
            }
            map
        });
        let key = fold_for_ntfs(part);
        let Some(indices) = folded.get(&key) else {
            return Ok(None);
        };
        disambiguate(rooted, parent, part, &self.entries, indices)
    }
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn disambiguate<'a>(
    rooted: &PlatformRootedDir,
    parent: &str,
    part: &str,
    entries: &'a [(String, EntryKind)],
    indices: &[usize],
) -> Result<Option<(&'a str, EntryKind)>, CheckpointError> {
    let requested = join_rel(parent, part);
    let Some(target_id) = rooted.entry_file_id(&requested)? else {
        return Ok(None);
    };
    let unproven = || {
        refuse(
            "restore/name-identity-unproven",
            format!("could not establish a unique on-disk spelling for {requested:?}"),
            JsonObject::new(),
        )
    };
    let mut matched = None;
    for &idx in indices {
        let (name, kind) = &entries[idx];
        if rooted.entry_file_id(&join_rel(parent, name))? == Some(target_id) {
            if matched.is_some() {
                return Err(unproven());
            }
            matched = Some((name.as_str(), *kind));
        }
    }
    matched.map(Some).ok_or_else(unproven)
}

fn load_dir_listing(
    rooted: &PlatformRootedDir,
    parent: &str,
) -> Result<Option<DirListing>, CheckpointError> {
    let raw = if parent.is_empty() {
        let root_handle = rooted.walk_root()?;
        Some(rooted.walk_list(&root_handle, ".", LIST_BUDGET)?)
    } else {
        match rooted.read_dir_bounded(parent, LIST_BUDGET) {
            Ok(Some(list)) => Some(list),
            Ok(None) => None,
            Err(e) if e.code == "fs/type-mismatch" => None,
            Err(e) => return Err(e),
        }
    };
    Ok(raw.map(DirListing::from_raw))
}

/// Resolve aliases using the held root and directory listings. Exact listing
/// names take precedence, so two hard links remain distinct directory entries.
pub(super) struct OnDiskPaths<'a> {
    rooted: &'a PlatformRootedDir,
    cache: HashMap<String, Option<DirListing>>,
}

impl<'a> OnDiskPaths<'a> {
    pub(super) fn new(rooted: &'a PlatformRootedDir) -> Self {
        Self {
            rooted,
            cache: HashMap::new(),
        }
    }

    pub(super) fn same_entry(&mut self, path: &str, other: &str, kind: EntryKind) -> bool {
        match (self.resolve(path), self.resolve(other)) {
            (Ok(Some((left, left_kind))), Ok(Some((right, right_kind)))) => {
                left == right && left_kind == kind && right_kind == kind
            }
            _ => false,
        }
    }

    pub(super) fn resolve(
        &mut self,
        rel: &str,
    ) -> Result<Option<(String, EntryKind)>, CheckpointError> {
        let mut parent = String::new();
        let mut parts = rel.split('/').peekable();
        while let Some(part) = parts.next() {
            if !self.cache.contains_key(&parent) {
                let loaded = load_dir_listing(self.rooted, &parent)?;
                self.cache.insert(parent.clone(), loaded);
            }
            let Some(listing) = self.cache.get_mut(&parent).and_then(Option::as_mut) else {
                return Ok(None);
            };
            let Some((matched_name, raw_kind)) = listing.lookup(self.rooted, &parent, part)? else {
                return Ok(None);
            };
            let next = join_rel(&parent, matched_name);
            let kind = if raw_kind == EntryKind::Unknown {
                match self.rooted.metadata(&next) {
                    Ok(Some(meta)) => meta.kind,
                    Ok(None) => return Ok(None),
                    Err(e) if e.code == "fs/type-mismatch" => return Ok(None),
                    Err(e) => return Err(e),
                }
            } else {
                raw_kind
            };
            if parts.peek().is_some() {
                if kind != EntryKind::Dir {
                    return Ok(None);
                }
                parent = next;
            } else {
                return Ok(Some((next, kind)));
            }
        }
        Ok(None)
    }
}

/// Phase 3 — durable evidence, minted bound to this run's own confirmation
/// receipt.
pub(crate) fn mint_intent(
    verified: &VerifiedFresh<'_>,
    authority: &crate::LiveTreeAuthority,
    plan: &super::RestorePlan,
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
                    }),
                ),
            };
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
                planned_deletes: plan.delete_paths.clone(),
                planned_writes: plan.entries.iter().map(|e| e.path().to_string()).collect(),
                plan_digest: Some(token.plan_digest.clone()),
                started_at: now_iso(),
                finished_at: None,
                lineage,
            }
        }
    };
    Ok(intent)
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
            non_apfs_rescue_bindings: Vec::new(),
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

    fn required_paths(
        rooted: &PlatformRootedDir,
        entries: &[ManifestEntry],
        skipped: &HashSet<&str>,
    ) -> Vec<String> {
        let mut paths: Vec<_> = super::non_apfs_rescue_bindings(rooted, entries, skipped)
            .unwrap()
            .into_iter()
            .map(|(_, listed)| listed)
            .collect();
        paths.sort_unstable();
        paths
    }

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

    #[cfg(target_os = "linux")]
    #[test]
    fn folded_rescue_does_not_force_capture_of_absent_spelling() {
        let dir = scratch("absent-fold");
        write_rel(&dir.0, "build/secret.bin", b"ignored");
        let rooted = PlatformRootedDir::open(&dir.0).unwrap();
        let entries = [write_entry("Build/secret.bin", b"new")];
        assert!(required_paths(&rooted, &entries, &HashSet::new()).is_empty());
    }

    #[test]
    fn non_apfs_rescue_bindings_resolve_on_disk_leaves_without_following_links() {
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
            write_entry("Build/x", b"ckpt"),
            write_entry("Build/Sub/y", b"ckpt"),
            write_entry("Foo.TMP", b"ckpt"),
            write_entry("exact.txt", b"ckpt"),
            write_entry("A_Dir", b"ckpt"),
            write_entry("A_File/child", b"ckpt"),
            write_entry("Sym_Dir/x", b"ckpt"),
            write_entry("A_Link", b"ckpt"),
            write_entry("absent/file", b"ckpt"),
            write_entry("skipped/file", b"ckpt"),
        ];
        let skipped = HashSet::from(["skipped/file"]);
        let rooted = PlatformRootedDir::open(&root).unwrap();
        let required = required_paths(&rooted, &entries, &skipped);

        let mut expected = vec!["exact.txt".to_string()];
        for (requested, listed) in [
            ("Build/Sub/y", "build/sub/Y"),
            ("Build/x", "build/x"),
            ("Foo.TMP", "foo.tmp"),
            ("A_Link", "a_link"),
        ] {
            if rooted.metadata(requested).unwrap().is_some() {
                expected.push(listed.to_string());
            }
        }
        expected.sort();
        assert_eq!(required, expected);

        // Also works when listings report DT_UNKNOWN (EntryKind::Unknown).
        let required_dt_unknown = {
            let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
            required_paths(&rooted, &entries, &skipped)
        };
        assert_eq!(required_dt_unknown, expected);
    }

    #[test]
    fn required_on_disk_leaves_rescue_ignored_writes_and_skip_siblings() {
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
        let required = required_paths(authority.rooted(), &entries, &HashSet::new());
        assert_eq!(required, vec!["build/x", "foo.tmp", "keep.txt"]);

        let req_refs: Vec<&str> = required.iter().map(String::as_str).collect();
        let request = CaptureRequest {
            ignore: Some(IgnoreSet::from_text("build/\n*.tmp\n")),
            ..CaptureRequest::default()
        };
        let mut sink = MemorySink::default();
        let outcome = authority
            .capture_rescue_files(request, &req_refs, &mut sink)
            .unwrap();
        let digests = RescueDigests::from_payload_for(&outcome.payload, true);

        // Folded manifest spellings match the rescued on-disk leaves.
        assert!(digests.get("Build/x").is_some());
        assert!(digests.get("build/x").is_some());
        assert!(digests.get("Foo.TMP").is_some());
        assert!(digests.get("keep.txt").is_some());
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
}
