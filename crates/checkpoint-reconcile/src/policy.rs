//! Reconciliation policy: the knobs the caller turns on `plan_reconcile`.
//!
//! Plain data with a `Default`; validated selectors. The policy carries only
//! *relative* boundary prefixes — the caller (who knows the absolute store
//! root and floor paths) converts them to root-relative form before planning,
//! so the plan itself never names an absolute path (a pinned
//! property).

use crate::manifest::ManifestEntry;
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::apfs::{ApfsBoundary, ApfsBoundaryKey, ApfsBoundaryPolicy, ApfsNamePolicy};

use crate::plan::Boundary;

/// Policy for one `plan_reconcile` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcilePolicy {
    /// APFS component comparison for a macOS destination.
    pub apfs_names: Option<ApfsNamePolicy>,
    /// Caller-supplied scope selectors; takes precedence over the scope
    /// captured with the manifest.
    /// `None` = use the manifest's scope (or the whole root if neither).
    /// Validate with [`validate_selectors`] before planning.
    pub scope: Option<Vec<String>>,
    /// Spelling of that selection as witnessed on the live destination.
    pub observed_scope: Option<Vec<String>>,
    /// Accept a destination whose root identity does not match the expected
    /// root id. When false, a mismatch refuses
    /// with `files/root-mismatch`.
    pub accept_different_root: bool,
    /// Explicit expected root id; takes precedence over the manifest's
    /// captured `root_id` (`expectRootId ?? payload.root_id`).
    pub expect_root_id: Option<String>,
    /// Echoed into `RootOverride::captured_for` when an override is accepted
    /// (`"prove"` for rehearsals, null for
    /// operator overrides).
    pub root_override_captured_for: Option<String>,
    /// Treat the destination filesystem as case-insensitive: refuse manifests
    /// whose paths collide after case folding.
    /// Defaults to `cfg!(windows)`.
    pub case_insensitive: bool,
    /// The destination is NTFS: refuse, before anything is changed, a
    /// manifest that names a path Windows cannot create (`<>"|?*`, control
    /// characters, a trailing dot or space, a device name, `:`).
    /// Defaults to `cfg!(windows)`; Linux captures may hold such names, so
    /// the check belongs to the destination, never to the capture.
    pub ntfs_names: bool,
    /// Match a destination entry to a manifest entry when their DIRECTORY
    /// parts are the same name under NTFS's case fold and the last component
    /// is spelled exactly alike. On a case-insensitive filesystem a directory
    /// renamed `Sub` to `SUB` after the save is still the directory the
    /// checkpoint means: `Sub/f.txt` is written into it, so the plan must see
    /// `SUB/f.txt` as that file, or the restore deletes and rewrites it on
    /// every run and `diff` shows changes that a restore cannot remove
    /// (docs/HAZARDS.md W17). Only unambiguous pairs match: a key that two
    /// manifest entries or two destination entries share compares exactly.
    /// Defaults to `cfg!(windows)`. Independent of `case_insensitive`, which
    /// REFUSES manifests whose names collide: a read-only comparison folds
    /// without refusing.
    pub fold_destination_dirs: bool,
    /// Compare the restore boundaries (protected names, the store and floor
    /// prefixes) under NTFS's case fold. Needed wherever one name opens
    /// another (`.GIT` opens `.git` on NTFS, FAT, SMB, a casefold directory:
    /// docs/HAZARDS.md W23); WRONG elsewhere, where `.GIT` is project data
    /// that capture saves and every restore must bring back. Defaults to
    /// `cfg!(windows)`; [`Self::for_destination`] sets it from the
    /// destination filesystem.
    pub fold_boundaries: bool,
    /// Refuse, before anything changes, a written path with a component
    /// that may be an alias of another name: an 8.3 short-name shape
    /// (`GIT~1`) or a trailing dot or space (`.git.`). Where Win32 rules apply
    /// or might (`NameSemantics::refuses_aliases`). Defaults to
    /// `cfg!(windows)`.
    pub refuse_aliases: bool,
    /// Root-relative directories that fold names below a root that does not
    /// (a `chattr +F` directory on ext4, f2fs or tmpfs): a path beneath one
    /// is judged by folded boundaries. Filled by the caller for the paths it
    /// matters for ([`boundary_differs_by_case`]).
    pub folding_dirs: Vec<String>,
    /// Whether the destination platform exposes observable modes
    /// (`MODE_OBSERVABLE = !win32`). When false the mode
    /// verdict is always `unenforceable` and no chmod is ever planned.
    pub mode_observable: bool,
    /// Root-relative prefix of the checkpoint store root, if the store lives
    /// inside the planned tree. `Some("")` means the store IS the planned
    /// root (everything is protected). Checked before floors.
    pub store_prefix: Option<String>,
    /// Root-relative prefixes of state floors inside the planned tree.
    pub floor_prefixes: Vec<String>,
    /// The patterns of what a save of the destination leaves out now: its own
    /// `.ckptignore`, or detected build output. What they name is
    /// left alone like what the source's rules name; a file in the way of a
    /// directory the source needs is the exception. Empty where there is no
    /// tree the user works in (a fresh one, a comparison).
    pub current_ignore: Vec<String>,
    /// For an abort: what the stopped restore wrote below a path where the
    /// source has a file ([`crate::ignored::written_in_place_of_a_file`]). It
    /// goes, ignored or not, while it still holds exactly that content.
    pub undo_written: Vec<ManifestEntry>,
}

impl Default for ReconcilePolicy {
    fn default() -> Self {
        Self {
            apfs_names: cfg!(target_os = "macos").then_some(ApfsNamePolicy::CONSERVATIVE),
            scope: None,
            observed_scope: None,
            accept_different_root: false,
            expect_root_id: None,
            root_override_captured_for: None,
            case_insensitive: cfg!(windows),
            ntfs_names: cfg!(windows),
            fold_destination_dirs: cfg!(windows),
            fold_boundaries: cfg!(windows),
            refuse_aliases: cfg!(windows),
            folding_dirs: Vec::new(),
            mode_observable: !cfg!(windows),
            store_prefix: None,
            floor_prefixes: Vec::new(),
            current_ignore: Vec::new(),
            undo_written: Vec::new(),
        }
    }
}

impl ReconcilePolicy {
    /// Add what the destination filesystem says about names (asked of its
    /// root handle, `checkpoint_fs::RootedDir::name_semantics`): a
    /// case-insensitive or Win32-named destination on any OS (a FAT stick,
    /// an SMB share, NTFS through ntfs3 on Linux) gets the same refusals and
    /// the same folded boundaries as Windows (docs/HAZARDS.md W24). Only ever
    /// adds: a platform default of `true` is never turned off.
    pub fn for_destination(mut self, names: checkpoint_fs::NameSemantics) -> Self {
        self.case_insensitive |= names.case_insensitive;
        self.ntfs_names |= names.ntfs_names;
        self.fold_destination_dirs |= names.is_proven_case_insensitive();
        self.fold_boundaries |= names.folds_boundaries();
        self.refuse_aliases |= names.refuses_aliases();
        self
    }

    /// Set the name rules from a held restore destination. Native APFS uses
    /// its component policy. On filesystems with per-directory casefold flags
    /// (Linux ext4/f2fs/tmpfs/bcachefs) names compare exactly: a restore that
    /// touches a folding directory there, the root included, is refused by
    /// [`crate::casefold_guard`] (#136).
    pub fn for_live_destination(self, authority: &crate::LiveTreeAuthority) -> Self {
        let mut policy = Self {
            apfs_names: authority.apfs_names(),
            fold_boundaries: authority.folds_restore_boundaries(),
            ..self.for_destination(authority.name_semantics())
        };
        if authority.supports_per_dir_casefold() {
            policy.fold_destination_dirs = false;
            policy.case_insensitive = false;
        }
        policy
    }

    /// Classify a root-relative restore path against the plan's boundaries.
    pub fn boundary_for(&self, rel: &str) -> Option<Boundary> {
        if let Some(policy) = self.apfs_boundary_policy() {
            return policy
                .protected_boundary(rel, self.store_prefix.as_deref(), &self.floor_prefixes)
                .map(apfs_boundary);
        }
        BoundaryPolicy::new(self).check(rel)
    }

    fn apfs_boundary_policy(&self) -> Option<ApfsBoundaryPolicy> {
        self.apfs_names.map(|names| ApfsBoundaryPolicy {
            names,
            fold_destination: self.fold_boundaries,
        })
    }
}

/// Is `rel` protected by a folded boundary and not by an exact one? Only
/// for such a path does it matter whether the directories above it fold
/// names (the caller then asks them, and lists the ones that do in
/// [`ReconcilePolicy::folding_dirs`]).
pub fn boundary_differs_by_case(policy: &ReconcilePolicy, rel: &str) -> bool {
    let mut boundary = BoundaryPolicy {
        apfs: None,
        store_prefix: policy.store_prefix.as_deref(),
        floor_prefixes: &policy.floor_prefixes,
        fold: false,
        folding_dirs: &[],
        nested_worktrees: &[],
    };
    if boundary.check(rel).is_some() {
        return false;
    }
    boundary.fold = true;
    boundary.check(rel).is_some()
}

/// Validate scope selectors, porting `normalizeScopeSelectors`
/// the empty string selects the
/// whole root; every other selector must be a C5-valid relative path. An
/// empty selector LIST is refused (`files/empty-scope`).
pub fn validate_selectors(selectors: &[String]) -> Result<(), CheckpointError> {
    if selectors.is_empty() {
        return Err(error::refusal(
            "files/empty-scope",
            "scope must name at least one selector",
            JsonObject::new(),
        ));
    }
    for selector in selectors {
        if selector.is_empty() {
            continue;
        }
        if let Err(err) = checkpoint_fs::validate_rel_path(selector) {
            return Err(error::refusal(
                "files/bad-scope",
                "scope selector is not a valid relative path",
                JsonObject::from([
                    ("selector", JsonValue::Str(selector.clone())),
                    ("reason", JsonValue::Str(err.message)),
                ]),
            ));
        }
    }
    Ok(())
}

/// Boundary classification, ported from `isProtectedPath`
/// Checks the store prefix
/// first, then floor prefixes, then protected directory names; a prefix equal
/// to the path, or the empty prefix, protects everything beneath it.
///
/// Where one name can open another (`fold_boundaries`: NTFS, FAT, SMB, a
/// casefold directory) every comparison folds case
/// (`checkpoint_fs::ntfs::fold_for_ntfs`): such a destination opens `.git`
/// for `.GIT` and the store for `.Checkpoints`, and the byte comparison
/// planned those as ordinary creates (docs/HAZARDS.md W23). Elsewhere the
/// comparison is exact: `.GIT` is project data there.
pub(crate) struct BoundaryPolicy<'a> {
    apfs: Option<ApfsPrefixes>,
    store_prefix: Option<&'a str>,
    floor_prefixes: &'a [String],
    fold: bool,
    folding_dirs: &'a [String],
    nested_worktrees: &'a [String],
}

impl<'a> BoundaryPolicy<'a> {
    pub(crate) fn new(policy: &'a ReconcilePolicy) -> Self {
        Self {
            apfs: policy.apfs_boundary_policy().map(|names| ApfsPrefixes {
                names,
                store: policy
                    .store_prefix
                    .as_deref()
                    .map(|path| names.boundary_key(path)),
                floors: policy
                    .floor_prefixes
                    .iter()
                    .map(|path| names.boundary_key(path))
                    .collect(),
            }),
            store_prefix: policy.store_prefix.as_deref(),
            floor_prefixes: &policy.floor_prefixes,
            fold: policy.fold_boundaries,
            folding_dirs: &policy.folding_dirs,
            nested_worktrees: &[],
        }
    }

    /// The linked Git worktrees found below the destination are boundaries
    /// too.
    pub(crate) fn with_nested_worktrees(mut self, worktrees: &'a [String]) -> Self {
        self.nested_worktrees = worktrees;
        self
    }

    /// The nested worktree `rel` is in, or stands above: a file written at
    /// `rel` would need the directory that holds the worktree gone.
    fn nested_worktree(&self, rel: &str) -> Option<Boundary> {
        let contains = |outer: &str, inner: &str| match &self.apfs {
            Some(apfs) => {
                let key = |path| apfs.names.boundary_key(path);
                key(outer).contains(&key(inner))
            }
            None => prefix_contains(outer, inner, self.fold || self.under_folding_dir(inner)),
        };
        self.nested_worktrees
            .iter()
            .find(|worktree| contains(worktree, rel) || contains(rel, worktree))
            .map(|worktree| Boundary::NestedWorktree(worktree.clone()))
    }

    /// Does a directory above `rel` fold names (listed by the caller)?
    fn under_folding_dir(&self, rel: &str) -> bool {
        self.folding_dirs.iter().any(|dir| {
            dir.is_empty() || (rel.len() > dir.len() && rel.starts_with(&format!("{dir}/")))
        })
    }

    /// Classify `rel` against the boundaries; `None` = not protected.
    pub(crate) fn check(&self, rel: &str) -> Option<Boundary> {
        self.check_fixed(rel).or_else(|| self.nested_worktree(rel))
    }

    fn check_fixed(&self, rel: &str) -> Option<Boundary> {
        if let Some(apfs) = &self.apfs {
            return apfs.check(rel).map(apfs_boundary);
        }
        let fold = self.fold || self.under_folding_dir(rel);
        let contains = |prefix| prefix_contains(prefix, rel, fold);
        if let Some(store) = self.store_prefix {
            if contains(store) {
                return Some(Boundary::CheckpointStore);
            }
        }
        for floor in self.floor_prefixes {
            if contains(floor) {
                return Some(Boundary::StateFloor);
            }
        }
        // PROTECTED_DIR_NAMES: any path segment equal to a protected name
        // (in any case, where the destination folds) protects the subtree.
        let protected = if fold {
            checkpoint_fs::ntfs::protected_metadata_name_any_case(rel)
        } else {
            checkpoint_format::layout::protected_metadata_name(rel)
        };
        if let Some(name) = protected {
            return Some(Boundary::ProtectedName(name.to_string()));
        }
        None
    }
}

struct ApfsPrefixes {
    names: ApfsBoundaryPolicy,
    store: Option<ApfsBoundaryKey>,
    floors: Vec<ApfsBoundaryKey>,
}

impl ApfsPrefixes {
    fn check(&self, rel: &str) -> Option<ApfsBoundary> {
        if self.store.is_some() || !self.floors.is_empty() {
            let key = self.names.boundary_key(rel);
            if self
                .store
                .as_ref()
                .is_some_and(|prefix| prefix.contains(&key))
            {
                return Some(ApfsBoundary::Store);
            }
            if self.floors.iter().any(|prefix| prefix.contains(&key)) {
                return Some(ApfsBoundary::Floor);
            }
        }
        self.names
            .protected_metadata_name(rel)
            .map(ApfsBoundary::Metadata)
    }
}

fn apfs_boundary(boundary: ApfsBoundary) -> Boundary {
    match boundary {
        ApfsBoundary::Store => Boundary::CheckpointStore,
        ApfsBoundary::Floor => Boundary::StateFloor,
        ApfsBoundary::Metadata(name) => Boundary::ProtectedName(name.to_string()),
    }
}

/// `prefix` contains `rel` when it is empty, equal to it, or a path prefix of
/// it — mirroring the ECMAScript string-prefix check after resolve
/// which is a plan-time *string* comparison, not
/// a realpath comparison. Components compare under the fold where the
/// destination folds (W23).
fn prefix_contains(prefix: &str, rel: &str, fold: bool) -> bool {
    if fold {
        checkpoint_fs::ntfs::prefix_contains_any_case(prefix, rel)
    } else {
        prefix.is_empty() || rel == prefix || rel.starts_with(&format!("{prefix}/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ManifestEntry, ObservedEntry, TreeManifest, TreeObservation};
    use crate::plan::{plan_reconcile, Conflict};
    use checkpoint_fs::apfs::measure_comparison_keys;

    #[test]
    fn admission_key_work_is_bounded_by_floors_and_candidates() {
        const FILES: usize = 200;
        const FLOORS: usize = 200;
        let policy = ReconcilePolicy {
            apfs_names: Some(ApfsNamePolicy::CONSERVATIVE),
            // Exercise the APFS admission and both fallback Win32 checks.
            fold_boundaries: true,
            ntfs_names: true,
            refuse_aliases: true,
            floor_prefixes: std::iter::once("LIVÉ-0".to_string())
                .chain((1..FLOORS).map(|index| format!("floor-{index}")))
                .collect(),
            ..ReconcilePolicy::default()
        };
        let source = TreeManifest::new(
            None,
            Vec::new(),
            None,
            (0..FILES)
                .map(|index| ManifestEntry::File {
                    path: format!("live\u{301}-{index}/file.txt"),
                    hash: Some("a".repeat(64)),
                    size: Some(1),
                    mode: None,
                })
                .collect(),
        )
        .unwrap();
        let dest = TreeObservation {
            entries: source
                .entries()
                .iter()
                .take(FILES / 2)
                .map(|entry| ObservedEntry::File {
                    path: entry.path().into(),
                    size: 1,
                    hash: None,
                    mode: None,
                })
                .collect(),
            ..TreeObservation::empty()
        };

        let (boundary, direct_keys) =
            measure_comparison_keys(|| policy.boundary_for("ordinary/file.txt"));
        assert!(boundary.is_none());
        assert!(
            direct_keys >= FLOORS * 2,
            "direct boundary keys: {direct_keys}"
        );

        let (plan, prepared_keys) =
            measure_comparison_keys(|| plan_reconcile(&source, &dest, &policy).unwrap());
        assert_eq!(plan.effects.len(), FILES - 1);
        assert!(plan.conflicts.iter().any(|conflict| matches!(conflict,
            Conflict::InertByBoundary { path, boundary: Boundary::StateFloor }
                if path == "live\u{301}-0/file.txt"
        )));
        // Count component keys from all planner phases, including name
        // admission, metadata boundaries, and observed counterparts.
        assert!(prepared_keys >= FLOORS + FILES);
        let bound = 32 * (FLOORS + FILES);
        assert!(
            prepared_keys <= bound,
            "prepared {prepared_keys} keys, bound was {bound}"
        );
    }

    #[test]
    fn a_nested_worktree_bounds_what_is_in_it_and_what_is_in_its_way() {
        let worktrees = ["agents/w1".to_string()];
        let apfs = Some(ApfsNamePolicy::CONSERVATIVE);
        for (apfs_names, fold) in [(None, false), (None, true), (apfs, false)] {
            let policy = ReconcilePolicy {
                apfs_names,
                fold_boundaries: fold,
                ..ReconcilePolicy::default()
            };
            let boundary = BoundaryPolicy {
                fold,
                ..BoundaryPolicy::new(&policy).with_nested_worktrees(&worktrees)
            };
            let bounded = |path| boundary.check(path).is_some();
            for path in ["agents/w1/a", "agents/w1", "agents"] {
                assert!(bounded(path), "{path}");
            }
            for path in ["agents/w10/a", "agents/other", "agent", "w1/a"] {
                assert!(!bounded(path), "{path}");
            }
            let folds = fold || apfs_names.is_some();
            assert_eq!(bounded("Agents/W1/a"), folds);
        }
    }

    #[test]
    fn prepared_apfs_boundaries_match_the_direct_policy() {
        for fold_boundaries in [false, true] {
            for floor in [
                "",
                "Café",
                "Straße",
                "a\u{0345}\u{0300}",
                "a\u{0345}\u{0300}/Café",
                "\u{200d}",
            ] {
                let policy = ReconcilePolicy {
                    apfs_names: Some(ApfsNamePolicy::CONSERVATIVE),
                    fold_boundaries,
                    store_prefix: Some(".checkpoints".into()),
                    floor_prefixes: vec![floor.to_string()],
                    ..ReconcilePolicy::default()
                };
                let prepared = BoundaryPolicy::new(&policy);
                for path in [
                    "",
                    "CAFÉ/notes",
                    "Cafe\u{301}/notes",
                    "STRASSE/file",
                    "a\u{03B9}\u{0300}/file",
                    "a\u{03B9}\u{0300}/Cafe\u{301}/file",
                    ".CHECKPOINTS/Café",
                    ".GIT/config",
                    "ordinary",
                ] {
                    assert_eq!(
                        prepared.check(path),
                        policy.boundary_for(path),
                        "{floor:?} vs {path:?}"
                    );
                }
            }
        }
    }
}
