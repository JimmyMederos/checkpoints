//! Whole-tree `--abort` clearing of blocking directories (issue #64, item 4).
//!
//! Ordinary restores (`load`, `restore-files`, `take`) and `--continue` never
//! remove a directory to make room for a file (docs/HAZARDS.md H73).
//!
//! A whole-tree `--abort` is different: the interrupted restore may have
//! deleted an original file (or symlink) `a` and started writing `a/b` before
//! crashing. Putting `a` back safely requires removing `a/b` (after rescuing it
//! first, with the ordinary last-look digest check in `delete_pass`) and then
//! removing the now-empty directory `a/` before `write_pass` recreates `a`.
//!
//! SAFETY INVARIANT: a blocking directory is eligible ONLY when a bounded
//! traversal through the held authority (re-walking each directory from the
//! root by path, no-follow and `no_cross_mounts` at every step — not a single
//! held-directory-handle walk) proves that:
//! - no writable manifest entry sits beneath it;
//! - neither the directory nor any descendant touches a protected boundary;
//! - every non-directory leaf inside it is already in `announcement.deletes`
//!   (so the rescue-first rule and `delete_pass`'s per-handle digest check
//!   cover every byte before anything is unlinked);
//! - no special file, mount point, unreadable directory, non-UTF-8 name, or
//!   budget overflow is encountered.
//!
//! Empty subdirectories beneath a clearable blocking directory (including
//! user-created empty subdirectories, which hold no file or link bytes) are
//! removed deepest-first so the original file or link can go back.
//!
//! If anything fails that proof, the directory stays in `blocked_writes` and
//! preflight refuses `restore/directory-in-the-way` before rescue or deletes.
//! If a new file appears inside the directory after rescue, `remove_empty_dir`
//! refuses (`ENOTEMPTY`) before `write_pass` runs and nothing unrescued is
//! deleted.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use checkpoint_capture::walk::WalkBudgets;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_fs::{ByteBudget, EntryKind};

use super::{apfs, refuse, RestorePlan, Site};
use crate::announce::Announcement;
use crate::apfs::ObservedPaths;
use crate::restore_names::NameResolver;
use crate::LiveTreeAuthority;

/// Blocking directories proven safe to remove (deepest-first) between
/// `delete_pass` and `write_pass` during a whole-tree `--abort`.
#[derive(Debug, Default, Clone)]
pub(crate) struct ClearableBlockingDirs {
    /// Original manifest paths cleared from `announcement.blocked_writes`.
    pub(crate) cleared_writes: Vec<String>,
    /// Top-level listed spellings of each cleared blocking directory (for
    /// post-rescue re-verification).
    pub(crate) cleared_roots: Vec<String>,
    /// Directories (deepest-first, listed spelling on APFS) to `rmdir` in
    /// Phase 4b, after `delete_pass` and before `write_pass`.
    pub(crate) dirs_to_remove: Vec<String>,
}

enum DeleteLookup<'a> {
    Apfs {
        observed: ObservedPaths,
        listed: HashSet<String>,
    },
    /// Planned deletes by folded name. A fold only nominates: the leaf must
    /// resolve, by on-disk identity, to the entry a planned delete opens.
    Folded {
        candidates: HashMap<String, Vec<&'a str>>,
        names: RefCell<NameResolver<'a>>,
    },
    Exact(HashSet<&'a str>),
}

impl<'a> DeleteLookup<'a> {
    fn new(
        authority: &'a LiveTreeAuthority,
        deletes: &'a [crate::announce::DeleteRow],
        bindings: Option<&apfs::Bindings>,
    ) -> Self {
        if let Some(policy) = authority.apfs_names() {
            let listed: HashSet<String> = deletes
                .iter()
                .map(|row| {
                    bindings
                        .map_or(row.path.as_str(), |b| b.delete_spelling(&row.path))
                        .to_string()
                })
                .collect();
            let observed = ObservedPaths::new(policy, listed.iter().map(String::as_str));
            return Self::Apfs { observed, listed };
        }
        if authority.proven_case_insensitive() {
            let mut candidates = HashMap::<_, Vec<_>>::new();
            for row in deletes {
                candidates
                    .entry(fold_for_ntfs(&row.path))
                    .or_default()
                    .push(row.path.as_str());
            }
            return Self::Folded {
                candidates,
                names: RefCell::new(NameResolver::new(authority)),
            };
        }
        let exact = deletes.iter().map(|row| row.path.as_str()).collect();
        Self::Exact(exact)
    }

    fn contains(&self, rel: &str, kind: EntryKind) -> bool {
        match self {
            Self::Apfs { observed, listed } => observed
                .find(rel)
                .ok()
                .flatten()
                .is_some_and(|matched| listed.contains(&matched)),
            Self::Folded { candidates, names } => {
                candidates.get(&fold_for_ntfs(rel)).is_some_and(|planned| {
                    planned
                        .iter()
                        .any(|&path| path == rel || names.borrow_mut().same_entry(rel, path, kind))
                })
            }
            Self::Exact(set) => set.contains(rel),
        }
    }
}

enum SurvivingWrites<'a> {
    Apfs(ObservedPaths),
    Folded(HashSet<String>),
    Exact(HashSet<&'a str>),
}

impl<'a> SurvivingWrites<'a> {
    fn new(
        authority: &LiveTreeAuthority,
        plan: &'a RestorePlan,
        skipped_writes: &HashSet<&str>,
    ) -> Self {
        let writable = plan
            .entries
            .iter()
            .map(|entry| entry.path())
            .filter(|path| !skipped_writes.contains(path));
        if let Some(policy) = authority.apfs_names() {
            return Self::Apfs(ObservedPaths::new(policy, writable));
        }
        if authority.proven_case_insensitive() {
            let mut dirs = HashSet::new();
            for path in writable {
                for (at, _) in path.match_indices('/') {
                    dirs.insert(fold_for_ntfs(&path[..at]));
                }
            }
            return Self::Folded(dirs);
        }
        let mut dirs = HashSet::new();
        for path in writable {
            for (at, _) in path.match_indices('/') {
                dirs.insert(&path[..at]);
            }
        }
        Self::Exact(dirs)
    }

    fn has_descendant(&self, dir: &str) -> bool {
        match self {
            Self::Apfs(observed) => observed.contains_directory(dir),
            Self::Folded(dirs) => dirs.contains(&fold_for_ntfs(dir)),
            Self::Exact(dirs) => dirs.contains(dir),
        }
    }
}

fn hits_boundary(authority: &LiveTreeAuthority, plan: &RestorePlan, rel: &str) -> bool {
    let root_real = authority.root_real();
    let display = root_real.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    crate::resolve::boundary_for(
        &display,
        root_real,
        plan.store_root_real.as_deref(),
        &plan.floor_paths,
        authority.name_semantics(),
        authority.apfs_boundary_names(),
        &|p| authority.folds_under(p),
    )
    .is_some()
}

/// Walk `dir` through `authority.rooted()` (enforcing no-follow and
/// `no_cross_mounts`), verifying every leaf is in `deletes` and no boundary,
/// special file, unreadable dir, or budget violation exists. Returns the
/// subtree's directories in deepest-first order, or `None` if not clearable.
fn collect_clearable_subtree(
    authority: &LiveTreeAuthority,
    plan: &RestorePlan,
    deletes: &DeleteLookup<'_>,
    surviving: &SurvivingWrites<'_>,
    dir: &str,
) -> Option<Vec<String>> {
    let budgets = WalkBudgets::default();
    let mut entries_seen: u64 = 0;
    let mut dirs = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn visit(
        authority: &LiveTreeAuthority,
        plan: &RestorePlan,
        deletes: &DeleteLookup<'_>,
        surviving: &SurvivingWrites<'_>,
        budgets: &WalkBudgets,
        dir: &str,
        depth: usize,
        entries_seen: &mut u64,
        dirs: &mut Vec<String>,
    ) -> bool {
        if depth > budgets.max_depth
            || surviving.has_descendant(dir)
            || hits_boundary(authority, plan, dir)
        {
            return false;
        }
        let rooted = authority.rooted();
        let Ok(Some(children)) = rooted.read_dir_bounded(dir, ByteBudget::DIR_ENTRIES) else {
            return false;
        };
        for child in children {
            *entries_seen = entries_seen.saturating_add(1);
            if *entries_seen > budgets.max_entries {
                return false;
            }
            let Some(name) = child.name.to_str() else {
                return false;
            };
            let rel = format!("{dir}/{name}");
            if hits_boundary(authority, plan, &rel) {
                return false;
            }
            let kind = match child.kind {
                EntryKind::Unknown => match rooted.metadata(&rel) {
                    Ok(Some(meta)) => meta.kind,
                    Ok(None) | Err(_) => return false,
                },
                other => other,
            };
            match kind {
                EntryKind::Dir => {
                    if !visit(
                        authority,
                        plan,
                        deletes,
                        surviving,
                        budgets,
                        &rel,
                        depth + 1,
                        entries_seen,
                        dirs,
                    ) {
                        return false;
                    }
                }
                EntryKind::File | EntryKind::Symlink => {
                    if !deletes.contains(&rel, kind) {
                        return false;
                    }
                }
                EntryKind::Other | EntryKind::Unknown => return false,
            }
        }
        dirs.push(dir.to_string());
        true
    }

    if visit(
        authority,
        plan,
        deletes,
        surviving,
        &budgets,
        dir,
        0,
        &mut entries_seen,
        &mut dirs,
    ) {
        Some(dirs)
    } else {
        None
    }
}

fn sort_deepest_first(dirs: &mut Vec<String>) {
    dirs.sort_by(|a, b| {
        b.split('/')
            .count()
            .cmp(&a.split('/').count())
            .then(a.cmp(b))
    });
    dirs.dedup();
}

/// Inspect `announcement.blocked_writes` for a whole-tree `--abort`, moving
/// every clearable blocking directory out of `blocked_writes` and into
/// `creates` + `emptied_dirs` (and adjusting APFS write bindings to expect a
/// vacant destination after Phase 4b removes the directory).
pub(crate) fn plan_clearable_blocking_dirs(
    authority: &LiveTreeAuthority,
    plan: &RestorePlan,
    skipped_writes: &HashSet<&str>,
    announcement: &mut Announcement,
    apfs: Option<&mut apfs::Bindings>,
) -> ClearableBlockingDirs {
    if announcement.blocked_writes.is_empty() {
        return ClearableBlockingDirs::default();
    }
    let deletes = DeleteLookup::new(authority, &announcement.deletes, apfs.as_deref());
    let surviving = SurvivingWrites::new(authority, plan, skipped_writes);
    let mut kept_blocked = Vec::new();
    let mut cleared_writes = Vec::new();
    let mut cleared_roots = Vec::new();
    let mut dirs_to_remove = Vec::new();

    for row in std::mem::take(&mut announcement.blocked_writes) {
        let dir_spelling = apfs
            .as_deref()
            .map_or(row.path.as_str(), |b| b.write_spelling(&row.path))
            .to_string();
        if let Some(sub_dirs) =
            collect_clearable_subtree(authority, plan, &deletes, &surviving, &dir_spelling)
        {
            cleared_writes.push(row.path.clone());
            cleared_roots.push(dir_spelling);
            if !announcement.creates.contains(&row.path) {
                announcement.creates.push(row.path);
            }
            dirs_to_remove.extend(sub_dirs);
        } else {
            kept_blocked.push(row);
        }
    }
    drop(deletes);
    announcement.blocked_writes = kept_blocked;

    if !cleared_writes.is_empty() {
        sort_deepest_first(&mut dirs_to_remove);
        let removed_set: HashSet<&str> = dirs_to_remove.iter().map(String::as_str).collect();
        announcement
            .kept_dirs
            .retain(|(dir, _)| !removed_set.contains(dir.as_str()));
        announcement
            .emptied_dirs
            .extend(dirs_to_remove.iter().cloned());
        sort_deepest_first(&mut announcement.emptied_dirs);
        if let Some(bindings) = apfs {
            bindings.clear_blocking_write_targets(&cleared_writes);
        }
    }

    ClearableBlockingDirs {
        cleared_writes,
        cleared_roots,
        dirs_to_remove,
    }
}

/// Post-rescue, pre-intent re-check: verify every cleared blocking directory
/// still holds only entries in `announcement.deletes` (so a late file dropped
/// into it during rescue stops before recording intent or deleting anything).
pub(crate) fn reverify_clearable_blocking_dirs(
    authority: &LiveTreeAuthority,
    plan: &RestorePlan,
    skipped_writes: &HashSet<&str>,
    announcement: &Announcement,
    bindings: Option<&apfs::Bindings>,
    planned: &ClearableBlockingDirs,
) -> Result<(), CheckpointError> {
    if planned.cleared_roots.is_empty() {
        return Ok(());
    }
    let deletes = DeleteLookup::new(authority, &announcement.deletes, bindings);
    let surviving = SurvivingWrites::new(authority, plan, skipped_writes);
    for dir in &planned.cleared_roots {
        if collect_clearable_subtree(authority, plan, &deletes, &surviving, dir).is_none() {
            return Err(refuse(
                "restore/directory-in-the-way",
                format!(
                    "blocking directory {dir:?} changed during the rescue and now holds entries \
                     this abort does not delete, so nothing was changed; move or remove it \
                     yourself or run --abort again"
                ),
                JsonObject::from([("path", JsonValue::from(dir.as_str()))]),
            ));
        }
    }
    Ok(())
}

/// Phase 4b — remove cleared blocking directories deepest-first AFTER
/// `delete_pass` has deleted their rescued files and BEFORE `write_pass`
/// restores the original file or symlink. Any non-empty or protected directory
/// refuses immediately so nothing unrescued is ever touched.
pub(crate) fn phase_remove_blocking_dirs(
    site: &Site<'_>,
    intent: Option<&crate::describe::RestoreIntent>,
    dirs_to_remove: &[String],
) -> Result<Vec<String>, CheckpointError> {
    if dirs_to_remove.is_empty() {
        return Ok(Vec::new());
    }
    site.authority.revalidate_binding().map_err(|e| {
        refuse(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    let paths = site.effect_paths();
    let mut removed = Vec::with_capacity(dirs_to_remove.len());
    for dir in dirs_to_remove {
        if hits_boundary(site.authority, site.plan, dir) {
            return Err(refuse(
                "restore/directory-in-the-way",
                format!(
                    "refusing to remove blocking directory {dir:?}: it is inside a protected \
                     boundary. {}",
                    site.resolve_with
                ),
                JsonObject::from([("path", JsonValue::from(dir.as_str()))]),
            ));
        }
        if let Err(error) = paths.check_husk(dir) {
            if matches!(site.rooted.metadata(dir), Ok(None)) {
                paths.record_husk_removal(dir);
                continue;
            }
            return Err(error);
        }
        // THE CASE RULE, ASKED AT THE RMDIR (W24), as at every unlink.
        crate::casefold_exec::refuse_live(
            &crate::casefold_exec::LiveSite {
                authority: site.authority,
                resolve_with: &site.resolve_with,
                recover: intent.map(|intent| (intent, site.control_dir)),
            },
            dir,
            crate::casefold_exec::LivePoint::Path,
            &|| {
                format!(
                    "the paths this abort deletes are deleted; {dir:?} and the entry it replaced \
                     are as they were"
                )
            },
        )?;
        match site.rooted.remove_empty_dir_no_xdev(dir) {
            Ok(()) => {
                paths.record_husk_removal(dir);
                removed.push(dir.clone());
                super::crash_point("restore:abort-dir-removed");
            }
            Err(e) if e.code == "ENOENT" => {
                // Already removed before Phase 4b reached it: update sibling
                // tracking and proceed so the original entry can be restored.
                paths.record_husk_removal(dir);
            }
            Err(e) => {
                return Err(refuse(
                    "restore/directory-in-the-way",
                    format!(
                        "refusing to remove blocking directory {dir:?} before restoring the \
                         original entry ({}): it is no longer empty or cannot be removed. {}",
                        e.message, site.resolve_with
                    ),
                    JsonObject::from([
                        ("path", JsonValue::from(dir.as_str())),
                        ("cause", JsonValue::from(e.code)),
                    ]),
                ));
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::describe::{
        AnnouncedTotals, Lineage, RestoreIntent, RestorePhase, RestoreTarget, VERB_LOAD,
        VERB_RESTORE_FILES, VERB_TAKE,
    };
    use crate::execute::{is_whole_tree_abort, RestoreContext};

    fn intent_with(verb: &str, scope: Option<Vec<String>>) -> RestoreIntent {
        RestoreIntent {
            phase: RestorePhase::Writing,
            root: "/work".to_string(),
            root_id: "r2-00000000000000000000000000000000".to_string(),
            rescue_ref: "pre-load-1206@abcd1234".to_string(),
            rescue_head: Some("pre-load-1206".to_string()),
            announced: AnnouncedTotals::default(),
            confirmed_unusual: true,
            unusual_reasons: vec![],
            planned_deletes: vec![],
            planned_writes: vec![],
            plan_digest: None,
            started_at: "2026-01-01T00:00:00.000Z".to_string(),
            finished_at: None,
            lineage: Some(Lineage {
                target: RestoreTarget {
                    verb: verb.to_string(),
                    target_id: "1".repeat(64),
                    target_head: None,
                    target_ref: "main".to_string(),
                    scope,
                    resolved_scope: None,
                },
                rescue_id: None,
                later_rescues: vec![],
                attempt: 1,
                durability_unconfirmed: false,
                durability_dirs: None,
                resolved_planned_paths: false,
                current_ignore: Default::default(),
            }),
        }
    }

    #[test]
    fn whole_tree_abort_gating_defaults_to_not_clearing() {
        // Missing supersede -> never clears.
        assert!(!is_whole_tree_abort(true, &RestoreContext::default()));
        // Missing lineage -> never clears.
        let mut no_lineage = intent_with(VERB_LOAD, None);
        no_lineage.lineage = None;
        assert!(!is_whole_tree_abort(
            true,
            &RestoreContext {
                supersede: Some(no_lineage),
                ..RestoreContext::default()
            }
        ));
        // Scoped restore -> never clears.
        assert!(!is_whole_tree_abort(
            true,
            &RestoreContext {
                supersede: Some(intent_with(VERB_LOAD, Some(vec!["a".into()]))),
                ..RestoreContext::default()
            }
        ));
        // `take` (even with scope: None) or unknown verb -> never clears.
        for verb in [VERB_TAKE, "other"] {
            assert!(!is_whole_tree_abort(
                true,
                &RestoreContext {
                    supersede: Some(intent_with(verb, None)),
                    ..RestoreContext::default()
                }
            ));
        }
        // Not aborting (`--continue` / ordinary restore) -> never clears.
        assert!(!is_whole_tree_abort(
            false,
            &RestoreContext {
                supersede: Some(intent_with(VERB_LOAD, None)),
                ..RestoreContext::default()
            }
        ));
        // Positively whole-tree `load` or `restore-files` abort -> clears.
        for verb in [VERB_LOAD, VERB_RESTORE_FILES] {
            assert!(is_whole_tree_abort(
                true,
                &RestoreContext {
                    supersede: Some(intent_with(verb, None)),
                    ..RestoreContext::default()
                }
            ));
        }
    }

    #[test]
    fn phase_remove_blocking_dirs_treats_already_absent_dir_as_removed() {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-abort-enoent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let _dir_guard = checkpoint_testdir::TestDir::adopt(&dir);
        let control_dir = dir.join("control");
        std::fs::create_dir_all(&control_dir).unwrap();
        let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
        let authority = LiveTreeAuthority::from_rooted(rooted, &dir).unwrap();
        let control = checkpoint_fs::PlatformRootedDir::open(&control_dir).unwrap();
        let plan = RestorePlan {
            delete_paths: vec![],
            source_tip: None,
            entries: vec![],
            store_root_real: None,
            floor_paths: vec![],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![],
            root_override: None,
            current_ignore: Default::default(),
        };
        let skipped = HashSet::new();
        let site = Site {
            authority: &authority,
            rooted: authority.rooted(),
            plan: &plan,
            skipped_writes: &skipped,
            apfs: None,
            control: &control,
            control_dir: &control_dir,
            root_real: authority.root_real().to_path_buf(),
            rescued: None,
            resolve_with: String::new(),
            rewrite_files: false,
        };
        // `a/already-gone` does not exist; Phase 4b skips ENOENT and still removes `a`.
        let removed =
            phase_remove_blocking_dirs(&site, None, &["a/already-gone".into(), "a".into()])
                .unwrap();
        assert_eq!(removed, vec!["a".to_string()]);
        assert!(!dir.join("a").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A blocking directory is clearable only when every leaf in it is a
    /// planned delete. On vfat `\u{212A}` (Kelvin sign) folds like a planned
    /// `a/k` under `fold_for_ntfs` yet is another file the abort never
    /// deletes, so `a/` must stay blocked (refused before the rescue) instead
    /// of failing its `rmdir` after the deletes.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn a_folded_sibling_of_a_planned_delete_keeps_the_directory_blocked() {
        const KELVIN: &str = "\u{212A}";
        let dir = std::env::temp_dir().join(format!(
            "ckpt-abort-fold-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let _dir_guard = checkpoint_testdir::TestDir::adopt(&dir);
        std::fs::write(dir.join("a/k"), b"planned").unwrap();
        std::fs::write(dir.join("a").join(KELVIN), b"not planned").unwrap();
        let held = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
        let authority = LiveTreeAuthority::from_rooted(held, &dir).unwrap();
        let authority = LiveTreeAuthority {
            names: checkpoint_fs::NameSemantics {
                case_insensitive: true,
                ..authority.names
            },
            per_dir_casefold: false,
            apfs_names: None,
            native_apfs: false,
            ..authority
        };
        assert!(authority.proven_case_insensitive());
        let plan = RestorePlan {
            delete_paths: vec!["a/k".into()],
            source_tip: None,
            entries: vec![],
            store_root_real: None,
            floor_paths: vec![],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![],
            root_override: None,
            current_ignore: Default::default(),
        };
        let rows = [crate::announce::DeleteRow {
            path: "a/k".into(),
            resolved: dir.join("a/k"),
            size: 7,
            is_link: false,
        }];
        let skipped = HashSet::new();
        let surviving = SurvivingWrites::new(&authority, &plan, &skipped);
        let clearable = |authority: &LiveTreeAuthority| {
            let deletes = DeleteLookup::new(authority, &rows, None);
            collect_clearable_subtree(authority, &plan, &deletes, &surviving, "a")
        };
        assert_eq!(clearable(&authority), None);
        std::fs::remove_file(dir.join("a").join(KELVIN)).unwrap();
        assert_eq!(clearable(&authority), Some(vec!["a".to_string()]));
        drop(surviving);
        drop(authority);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
