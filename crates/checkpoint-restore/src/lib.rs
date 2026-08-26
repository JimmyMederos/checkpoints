//! checkpoint-restore — the Gate 4 materializer core.
//!
//! Ports the frozen engine's live-tree mutation surface
//! (`files-restore.mjs`, `load-verb.mjs`, `take-verb.mjs`) under the pins in
//! `rust-campaign/GATE4-INTERFACES.md`:
//!
//! - this crate writes the LIVE project tree, never a store root; every
//!   write/delete flows through an owned [`LiveTreeAuthority`] whose rooted
//!   filesystem handle is the ONLY way to reach the mutator paths — read-only
//!   APIs never construct one;
//! - resolve-before-touch laws (`resolveForUnlink`/`resolveForWrite`): the
//!   parent chain is resolved with realpath, the final component appended
//!   WITHOUT following links; containment AND protected-boundary checks are
//!   asked of the RESOLVED path (either alone was a real escape);
//! - measured consequence: sizes come from the resolved lstat, never from
//!   plan rows — the ceremony's numbers are structurally impossible to fake;
//! - durable restore intent BEFORE execution; stale plans refuse.

#![forbid(unsafe_code)]

pub mod announce;
pub mod describe;
pub mod execute;
pub mod rescue;
pub mod resolve;
pub mod write;

pub mod consequence_json;
pub use execute::{execute_restore, ExecuteArgs, ExecuteOutcome, RestorePlan};

use checkpoint_format::CheckpointError;
use checkpoint_fs::backend::HandleIdentity;
use checkpoint_fs::PlatformRootedDir;
use std::path::{Component, Path, PathBuf};

/// The write-authority token for live-tree mutation (GATE4-INTERFACES.md pin
/// 7). There is NO constructor taking a bare path: acquisition requires a
/// PREVIOUSLY ACQUIRED rooted handle (the checkpoint-fs witnessed authority)
/// plus the path it was opened from, and the two are VERIFIED AGAINST EACH
/// OTHER by device+inode before any token exists. Read-side APIs never hold
/// rooted handles, so they cannot mint this token. Deliberately NOT
/// Clone/Copy. (Exit-review rounds: acquire(&Path) opened its own handle;
/// borrowing let the token outlive it). Windows mints through the SAME
/// shape of proof: a fresh win32-backend open of the claimed path must
/// report the SAME GetFileInformationByHandle identity as the held handle;
/// remaining non-Unix/non-Windows targets FAIL CLOSED.)
pub struct LiveTreeAuthority {
    root_real: PathBuf,
    /// The witnessed (device, inode) of the authoritative root. Re-witnessed
    /// by the Wave-2 mutators before every destructive phase. Unread until
    /// those paths land — carried from acquisition so verification cannot
    /// be skipped.
    #[allow(dead_code)]
    identity: HandleIdentity,
    /// The OWNED witnessed handle. Structurally, this token cannot outlive
    /// the verified place, and every future mutator path runs its rooted
    /// operations through THIS — no re-opening from a caller-supplied name.
    /// Unused until the Wave-2 mutators land; its ownership IS the boundary.
    #[allow(dead_code)]
    rooted: PlatformRootedDir,
}

impl LiveTreeAuthority {
    /// Mint the token FROM an already-witnessed rooted handle. The claimed
    /// path must canonicalize to a directory whose (device, inode) matches
    /// the handle's own identity witness — proving the caller holds the
    /// real place and not just its name.
    pub fn from_rooted(rooted: PlatformRootedDir, claimed_root: &Path) -> std::io::Result<Self> {
        let identity = rooted.identity();
        let root_real = std::fs::canonicalize(claimed_root)?;
        #[cfg_attr(not(unix), allow(unused_variables))]
        // windows re-opens the claim through the backend; other targets fail closed
        let meta = std::fs::metadata(&root_real)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.dev() != identity.device || meta.ino() != identity.inode {
                return Err(std::io::Error::other(
                    "live-tree authority: claimed root does not match the rooted handle's witnessed identity",
                ));
            }
        }
        #[cfg(windows)]
        {
            // THE WINDOWS IDENTITY LEG (Gate-4 review round 5, F5): re-open
            // the CLAIMED path through the same win32 backend and compare
            // its GetFileInformationByHandle witness (volume serial + file
            // index) against the held handle's — std's by-handle metadata
            // accessors are still unstable, so this comparison runs through
            // the ONE unsafe surface fs already owns. A mismatch refuses
            // exactly like the Unix arm.
            use checkpoint_fs::backend::DirHandle;
            let claimed = checkpoint_fs::backend::windows_impl::WinDir::open_root(&root_real)?;
            let claimed_identity = claimed.identity()?;
            if claimed_identity.device != identity.device
                || claimed_identity.inode != identity.inode
            {
                return Err(std::io::Error::other(
                    "live-tree authority: claimed root does not match the rooted handle's witnessed identity",
                ));
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            // FAIL CLOSED: platform identity verification is not
            // implemented on remaining targets, so acquisition NEVER
            // accepts. A handle for directory A plus a claim for directory
            // B must not mint authority for B (exit-review round 3).
            let _ = (meta, identity);
            return Err(std::io::Error::other(
                "live-tree authority: root identity verification is unimplemented on this platform; refusing to mint (fail closed)",
            ));
        }
        Ok(LiveTreeAuthority {
            root_real,
            identity,
            rooted,
        })
    }

    /// The REAL root this authority resolves to.
    /// The witnessed identity as a stable string for intent records.
    /// Re-witness the root binding: the named path must STILL resolve to
    /// the directory witnessed at acquisition. Wave-2 mutators call this
    /// before every destructive step.
    pub fn revalidate_binding(&self) -> Result<(), checkpoint_format::CheckpointError> {
        self.rooted.revalidate_binding()
    }

    pub fn identity_summary(&self) -> String {
        let id = self.rooted.identity();
        format!("{}:{}", id.device, id.inode)
    }

    pub fn root_real(&self) -> &Path {
        &self.root_real
    }

    /// The OWNED rooted handle — the ONLY route to mutation. Crate-internal:
    /// readers outside never see it, so they cannot route through it.
    pub(crate) fn rooted(&self) -> &PlatformRootedDir {
        &self.rooted
    }

    /// READ-ONLY observation doors (Wave-3 re-review P1: a method named
    /// "observe" is not read-only when it returns the mutating type).
    /// These expose ONLY walking and hashing, each executing through the
    /// owned handle so composition verbs plan against the SAME witnessed
    /// directory execution pins. No write/metadata-mutation operation is
    /// reachable from outside this crate; acquisition still requires
    /// [`Self::from_rooted`]'s device+inode proof.
    /// Walk the tree through the owned handle.
    pub fn walk_observed(
        &self,
        boundary: &checkpoint_capture::walk::Boundary,
        ignore: &checkpoint_capture::ignore::IgnoreSet,
    ) -> Result<checkpoint_capture::walk::WalkOutput, CheckpointError> {
        checkpoint_capture::walk::walk_tree(
            self.rooted(),
            boundary,
            ignore,
            checkpoint_capture::walk::WalkBudgets::default(),
        )
        .map_err(|e| {
            checkpoint_format::error::refusal(
                "verbs/observe-failed",
                e.to_string(),
                checkpoint_format::JsonObject::new(),
            )
        })
    }

    /// Stream-hash one file through the owned handle.
    pub fn hash_file_observed(&self, rel: &str) -> Result<Option<String>, CheckpointError> {
        use checkpoint_fs::ByteBudget;
        Ok(self
            .rooted()
            .hash_file_streaming(rel, ByteBudget::FILES_CONTENT)?
            .map(|(_, hex)| hex))
    }

    /// THE SEALED LIVE EFFECT SITE (Gate-4 review round 5, F1): the only
    /// constructive-effect adapter this crate exposes, minted solely by an
    /// OWNED [`LiveTreeAuthority`] — the token whose existence already
    /// proves the device/inode identity test passed at acquisition. No bare
    /// `RootedDir` can reach it; read-only APIs never hold one.
    pub fn effects(&self) -> LiveEffects<'_> {
        LiveEffects {
            rooted: self.rooted(),
        }
    }
}

/// The live adapter implementing checkpoint-reconcile's sealed
/// [`checkpoint_reconcile::EffectSite`]: constructible ONLY through
/// [`LiveTreeAuthority::effects`]. Its fields are private to this crate and
/// the seal supertrait is implemented here and nowhere else.
pub struct LiveEffects<'a> {
    rooted: &'a PlatformRootedDir,
}

impl checkpoint_reconcile::__conductor_seal::EffectHostSeal for LiveEffects<'_> {}

impl checkpoint_reconcile::EffectSite<checkpoint_fs::PlatformDir> for LiveEffects<'_> {
    fn site_root(&self) -> &PlatformRootedDir {
        self.rooted
    }
    fn site_prefix(&self) -> String {
        String::new()
    }
}

/// `isInsideRoot` (`files-restore.mjs:65`) under JS `path.resolve`
/// normalization semantics: the target is normalized LEXICALLY FIRST
/// (`a/../b` collapses; an escape above the root refuses), THEN compared
/// component-wise against the root. Checking only the first relative
/// component accepted `/root/a/../../escape` — exit-review P1.
pub fn is_inside_root(root: &Path, target: &Path) -> bool {
    let Ok(rel) = target.strip_prefix(root) else {
        return false;
    };
    // Lexical normalization of the relative side.
    let mut depth: usize = 0;
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                depth = match depth.checked_sub(1) {
                    Some(d) => d,
                    None => return false, // escaped above the root
                };
            }
            Component::Normal(_) => depth += 1,
            Component::Prefix(_) | Component::RootDir => return false,
        }
    }
    // Non-empty INSIDE result: at least one normalized component remains.
    depth > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_is_strict_and_component_wise() {
        let root = Path::new("/work/root");
        assert!(is_inside_root(root, Path::new("/work/root/a/b.txt")));
        assert!(!is_inside_root(root, Path::new("/work/root"))); // itself
        assert!(!is_inside_root(root, Path::new("/work/rooted"))); // sibling prefix
        assert!(!is_inside_root(root, Path::new("/elsewhere/x")));
    }

    #[test]
    fn containment_normalizes_before_judging() {
        let root = Path::new("/work/root");
        // Interior up-and-over NORMALIZES back inside (JS path.resolve law).
        assert!(is_inside_root(root, Path::new("/work/root/a/../b.txt")));
        assert!(is_inside_root(root, Path::new("/work/root/a/./b")));
        // Nested escapes refuse — the exit-review P1 shape.
        assert!(!is_inside_root(
            root,
            Path::new("/work/root/a/../../escape")
        ));
        assert!(!is_inside_root(
            root,
            Path::new("/work/root/a/b/../../../c")
        ));
    }

    #[test]
    fn authority_resolves_symlinks_at_open() {
        let dir = std::env::temp_dir().join(format!("ckpt-restore-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, dir.join("link")).unwrap();
        // The handle arrives WITNESSED from checkpoint-fs; the token mints
        // only against it.
        let rooted = checkpoint_fs::PlatformRootedDir::open(&real).unwrap();
        let auth = LiveTreeAuthority::from_rooted(rooted, &real).unwrap();
        assert_eq!(auth.root_real(), std::fs::canonicalize(&real).unwrap());

        // A DIFFERENT directory claiming to be the root refuses on the
        // device+inode comparison (fresh handle: from_rooted consumes).
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let rooted2 = checkpoint_fs::PlatformRootedDir::open(&real).unwrap();
        assert!(LiveTreeAuthority::from_rooted(rooted2, &other).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::resolve::*;
    use super::*;

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("ckpt-restore-resolve-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(p.join("inner")).unwrap();
            TempRoot(p)
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn authority(root: &Path) -> LiveTreeAuthority {
        let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
        LiveTreeAuthority::from_rooted(rooted, root).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn parent_link_swap_escapes_and_refuses() {
        let t = TempRoot::new("escape");
        // GENUINELY outside the root: a sibling directory in temp.
        let outside =
            std::env::temp_dir().join(format!("ckpt-restore-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"x").unwrap();
        // inner is a REAL dir; swap it for a link to outside AFTER planning.
        std::fs::remove_dir_all(t.0.join("inner")).unwrap();
        std::os::unix::fs::symlink(&outside, t.0.join("inner")).unwrap();
        let auth = authority(&t.0);
        // R-G4-1: a symlinked ANCESTOR is a typed CannotTell — the owned
        // handle will not reveal where the link lands, so refusing beats
        // both classifying AND the lie of "gone".
        match resolve_for_unlink(&auth, "inner/secret.txt", None, &[]) {
            UnlinkResolution::CannotTell { error } => {
                assert_eq!(error.code, "fs/type-mismatch");
            }
            other => panic!("expected cannot-tell, got {other:?}"),
        }
        // The link AT the target itself is unlinked AS A LINK (ok, is_link).
        std::os::unix::fs::symlink("/definitely/elsewhere", t.0.join("inner2-link")).unwrap();
        match resolve_for_unlink(&auth, "inner2-link", None, &[]) {
            UnlinkResolution::Ok { is_link, .. } => assert!(is_link),
            other => panic!("expected ok link, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn gone_directory_and_boundaries() {
        let t = TempRoot::new("states");
        let auth = authority(&t.0);
        std::fs::write(t.0.join("f.txt"), b"hello").unwrap();
        assert!(matches!(
            resolve_for_unlink(&auth, "missing.txt", None, &[]),
            UnlinkResolution::Gone
        ));
        assert!(matches!(
            resolve_for_unlink(&auth, "inner", None, &[]),
            UnlinkResolution::Directory { .. }
        ));
        match resolve_for_unlink(&auth, "f.txt", None, &[]) {
            UnlinkResolution::Ok { size, is_link, .. } => {
                assert_eq!(size, 5);
                assert!(!is_link);
            }
            other => panic!("expected ok, got {other:?}"),
        }
        // Protected: .git segment anywhere under the root.
        std::fs::create_dir_all(t.0.join(".git/hooks")).unwrap();
        assert!(matches!(
            resolve_for_unlink(&auth, ".git/hooks/pre-commit", None, &[]),
            UnlinkResolution::Protected { boundary, .. } if boundary == ".git"
        ));
        // Protected: store root boundary (real-resolved).
        let store = t.0.join("mystore");
        std::fs::create_dir_all(&store).unwrap();
        let store_real = std::fs::canonicalize(&store).unwrap();
        assert!(matches!(
            resolve_for_unlink(&auth, "mystore/x", Some(store_real.as_path()), &[]),
            UnlinkResolution::Protected { boundary, .. } if boundary == "checkpoint-store"
        ));
    }
}

#[cfg(test)]
mod write_tests {
    use super::write::*;
    use super::*;

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("ckpt-restore-write-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempRoot(p)
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn authority(root: &Path) -> LiveTreeAuthority {
        let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
        LiveTreeAuthority::from_rooted(rooted, root).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn create_through_link_to_absent_target_escapes_at_ancestor() {
        // THE LAW THIS EXISTS FOR: mkdir -p through a link pointing at a
        // not-yet-existing directory CREATES it outside the root. The
        // ancestor check must speak BEFORE any mkdir runs.
        let t = TempRoot::new("ancestor-escape");
        let outside =
            std::env::temp_dir().join(format!("ckpt-restore-write-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        // inner -> outside (an EXISTING outside directory; the swap IS the
        // scenario). Parent inner/deep is absent, so creation is needed and
        // the deepest-existing-ancestor check must speak FIRST.
        let _ = std::fs::remove_dir_all(t.0.join("inner"));
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, t.0.join("inner")).unwrap();

        let auth = authority(&t.0);
        // PHASE 1 — OBSERVE (dry-run safe): reports NeedsCreate, touches
        // nothing, refuses nothing on absent chains.
        // R-G4-1: observation REFUSES too — the handle walk sees the
        // swapped parent immediately; nothing is created, ever.
        match super::write::observe_for_write(&auth, "inner/deep/file.txt", None, &[]).unwrap() {
            WriteResolution::Refused { error } => {
                assert_eq!(error.code, "fs/type-mismatch")
            }
            other => panic!("expected refused at observation, got {other:?}"),
        }
        // PHASE 2 — CREATE (post-consent): the handle re-witnesses every
        // component on descent; the link swap is a TYPED refusal here.
        // Typed-law assertion: CODE EQUALITY, not substring.
        match super::write::create_parents_for(&auth, "inner/deep/file.txt") {
            Err(err) => assert_eq!(err.code, "fs/type-mismatch"),
            Ok(()) => panic!("creation through a swapped parent must refuse"),
        }
        // AND nothing was created through the link.
        assert!(
            std::fs::read_dir(&outside).unwrap().count() == 0,
            "the guard must run before mkdir creates through the link"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn ordinary_create_inside_root_is_ok_and_creates_parents() {
        let t = TempRoot::new("create-ok");
        let auth = authority(&t.0);
        let resolved = match resolve_for_write(&auth, "a/b/c.txt", None, &[]).unwrap() {
            WriteResolution::Ok { resolved, .. } => resolved,
            other => panic!("expected ok, got {other:?}"),
        };
        assert_eq!(resolved, t.0.join("a/b/c.txt"));
        // The parent chain now REALLY exists and resolves inside.
        assert!(t.0.join("a/b").is_dir());
        assert!(resolved.starts_with(std::fs::canonicalize(&t.0).unwrap()));
    }

    #[test]
    fn boundaries_hold_for_writes() {
        let t = TempRoot::new("write-boundaries");
        let auth = authority(&t.0);
        std::fs::create_dir_all(t.0.join(".git/hooks")).unwrap();
        assert!(matches!(
            resolve_for_write(&auth, ".git/hooks/pre-commit", None, &[]).unwrap(),
            WriteResolution::Protected { boundary, .. } if boundary == ".git"
        ));
        // Escaped via an existing sibling link at a parent name.
        #[cfg(unix)]
        {
            let outside =
                std::env::temp_dir().join(format!("ckpt-restore-wb-out-{}", std::process::id()));
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, t.0.join("leak")).unwrap();
            match super::write::observe_for_write(&auth, "leak/x.txt", None, &[]).unwrap() {
                // R-G4-1: symlink descent is a TYPED refusal, not an
                // escaped classification (the handle never reveals where
                // the link lands; refusing is stronger than classifying).
                WriteResolution::Refused { error } => {
                    assert_eq!(error.code, "fs/type-mismatch");
                }
                other => panic!("expected refused, got {other:?}"),
            }
            let _ = std::fs::remove_dir_all(&outside);
        }
    }
}

#[cfg(test)]
mod write_observe_tests {
    use super::*;
    use crate::write::{observe_for_write, WriteResolution};

    #[test]
    fn existing_parent_observation_is_ok_not_needs_create() {
        // RE-REVIEW CORRECTION: converting every Ok to NeedsCreate
        // misreported ordinary writes as creations. Existing-parent
        // observations stay Ok; only the absent-parent branch speaks
        // NeedsCreate — and observation never creates anything either way.
        let dir = std::env::temp_dir().join(format!("ckpt-observe-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let auth = {
            let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
            LiveTreeAuthority::from_rooted(rooted, &dir).unwrap()
        };
        match observe_for_write(&auth, "a/f.txt", None, &[]).unwrap() {
            WriteResolution::Ok { resolved, .. } => {
                assert_eq!(resolved, dir.join("a/f.txt"))
            }
            other => panic!("existing parent must observe Ok, got {other:?}"),
        }
        // Absent parent: NeedsCreate, and NOTHING created on disk.
        match observe_for_write(&auth, "missing/f.txt", None, &[]).unwrap() {
            WriteResolution::NeedsCreate { .. } => {}
            other => panic!("expected needs-create, got {other:?}"),
        }
        assert!(!dir.join("missing").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod announce_tests {
    use crate::announce::*;

    fn announcement(count: u64, bytes: u64) -> Announcement {
        Announcement {
            root: "/work".to_string(),
            deletes: (0..count)
                .map(|i| DeleteRow {
                    path: format!("f{i}.txt"),
                    resolved: std::path::PathBuf::from(format!("/work/f{i}.txt")),
                    size: if i == 0 { bytes } else { 0 },
                    is_link: false,
                })
                .collect(),
            ..Announcement::default()
        }
    }

    fn enumerated(paths: &[&str]) -> Option<CapturedPaths> {
        Some(CapturedPaths::Enumerated(
            paths.iter().map(|p| p.to_string()).collect(),
        ))
    }

    #[test]
    fn thresholds_escalate_and_blindness_is_not_reassurance() {
        let t = DEFAULT_DELETE_THRESHOLDS;
        let small = assess_delete_set(
            &announcement(2, 10),
            enumerated(&["f0.txt", "f1.txt"]).as_ref(),
            t,
        );
        assert!(!small.unusual && !small.cannot_tell);

        let big = assess_delete_set(&announcement(200, 10), enumerated(&["f0.txt"]).as_ref(), t);
        assert!(big.unusual && !big.cannot_tell);
        assert_eq!(big.reasons[0].0, "count-over-threshold");

        // THE LAW: cannot-tell escalates exactly like unusual.
        let blind = assess_delete_set(&announcement(2, 10), None, t);
        assert!(blind.unusual && blind.cannot_tell);
        assert_eq!(blind.reasons[0].0, "never-captured-unknowable");
    }

    #[test]
    fn never_captured_paths_escalate_by_name() {
        let a = announcement(2, 10);
        let assessment = assess_delete_set(
            &a,
            enumerated(&["f0.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        assert!(assessment.unusual && !assessment.cannot_tell);
        assert_eq!(assessment.never_captured, vec!["f1.txt".to_string()]);
    }

    #[test]
    fn unmeasurable_deletes_make_the_assessment_refuse() {
        // RE-REVIEW #4: cannot_tell_deletes is LOAD-BEARING. Enumerated
        // captured set, ZERO measured deletes — the unmeasurable target
        // alone must yield cannot_tell with a typed reason, so the
        // execution door refuses instead of the line being ceremonial.
        let mut a = Announcement {
            root: "/work".to_string(),
            ..Announcement::default()
        };
        a.cannot_tell_deletes.push((
            "swap/deep.txt".to_string(),
            checkpoint_format::error::refusal(
                "fs/type-mismatch",
                "ancestor is a symlink",
                checkpoint_format::JsonObject::new(),
            ),
        ));
        let assessment = assess_delete_set(
            &a,
            enumerated(&["f0.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        assert!(assessment.cannot_tell && assessment.unusual);
        assert_eq!(assessment.reasons[0].0, "delete-cannot-tell");
    }

    #[test]
    fn orphan_matcher_is_the_exact_frozen_shape_in_any_segment() {
        // The generated shape: write-<hex>-<16 lowercase hex>.tmp
        assert!(is_orphan_staging("write-deadbeef-0123456789abcdef.tmp"));
        assert!(is_orphan_staging(
            "sub/dir/write-cafe1234-abcdef0123456789.tmp"
        ));
        // NOT a substring test: a user's own files are their own.
        assert!(!is_orphan_staging("write-notes.tmp"));
        assert!(!is_orphan_staging("write-1-short.tmp"));
        assert!(!is_orphan_staging("notes/write-x.tmp"));
        assert!(!is_orphan_staging("write-abc-0123456789ABCDEF.tmp"));
        assert!(!is_orphan_staging("write-abc-0123456789abcdef.txt"));
    }

    #[test]
    fn orphan_staging_excluded_from_escalation_and_alone_not_unusual() {
        // Genuine litter: named, but NEVER a reason on its own — naming our
        // own leftovers must not make the next restore louder (oracle law).
        let mut a = announcement(2, 10);
        a.deletes.push(DeleteRow {
            path: "write-1234-abcd0123456789ef.tmp".to_string(),
            resolved: std::path::PathBuf::from("/work/write-1234-abcd0123456789ef.tmp"),
            size: 999,
            is_link: false,
        });
        let assessment = assess_delete_set(
            &a,
            enumerated(&["f0.txt", "f1.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        assert!(!assessment.unusual, "litter alone must not be unusual");
        assert_eq!(assessment.never_captured, Vec::<String>::new());

        // A USER file that merely resembles litter escalates by name.
        let mut b = announcement(2, 10);
        b.deletes.push(DeleteRow {
            path: "write-notes.tmp".to_string(),
            resolved: std::path::PathBuf::from("/work/write-notes.tmp"),
            size: 999,
            is_link: false,
        });
        let assessment_b = assess_delete_set(
            &b,
            enumerated(&["f0.txt", "f1.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        assert!(assessment_b.unusual);
        assert_eq!(
            assessment_b.never_captured,
            vec!["write-notes.tmp".to_string()]
        );
    }

    #[test]
    fn top_paths_rank_by_bytes_desc_then_path() {
        let mut a = announcement(3, 1);
        a.deletes[0].size = 100;
        a.deletes[1].size = 300;
        a.deletes[2].size = 200;
        let lines = render_announcement(
            &a,
            &assess_delete_set(
                &a,
                enumerated(&["f0.txt", "f1.txt", "f2.txt"]).as_ref(),
                DEFAULT_DELETE_THRESHOLDS,
            ),
        );
        // bytes DESC then path: f1(300), f2(200), f0(100)
        assert!(lines[1].contains("f1.txt (300 bytes"));
        assert!(lines[2].contains("f2.txt (200 bytes"));
        assert!(lines[3].contains("f0.txt (100 bytes"));
    }

    #[test]
    fn empty_delete_set_does_not_escalate_blindness() {
        let a = assess_delete_set(&announcement(0, 0), None, DEFAULT_DELETE_THRESHOLDS);
        assert!(!a.unusual && !a.cannot_tell);
    }

    #[test]
    fn rendering_combines_overwrites_and_shouts_assessment() {
        let mut a = announcement(12, 5);
        a.deletes[0].is_link = true;
        a.overwrites.push(OverwriteRow {
            path: "kept.txt".to_string(),
            bytes_at_risk: 40,
            new_size: Some(9),
            is_link: false,
        });
        let assessment = assess_delete_set(
            &a,
            Some(&CapturedPaths::CannotTell {
                reason: "store unreadable".into(),
            }),
            DEFAULT_DELETE_THRESHOLDS,
        );
        let lines = render_announcement(&a, &assessment);
        assert!(lines[0].starts_with("This restore will DESTROY 13 file(s), 45 bytes"));
        assert!(lines.iter().any(|l| l.starts_with("  DELETE 12")));
        assert!(lines.iter().any(|l| l.starts_with(
            "  OVERWRITE 1 file(s), 40 bytes — in the checkpoint, and CHANGED SINCE."
        )));
        assert!(lines
            .iter()
            .any(|l| l.contains("a link — the link only, never its target")));
        assert!(lines.iter().any(|l| l.contains("...and 2 more")));
        assert!(lines.iter().any(|l| l.starts_with("!! CANNOT TELL")));
        assert!(lines
            .iter()
            .any(|l| l.starts_with("!! UNUSUAL: cannot determine whether any of these 12")));
        // THE NON-DESTRUCTIVE REMAINDER renders too.
        assert!(lines
            .iter()
            .any(|l| l.starts_with("Restoring 0 new file(s)")));
    }

    #[test]
    fn delete_only_headline_stays_delete_only() {
        let a = announcement(3, 7);
        let lines = render_announcement(
            &a,
            &assess_delete_set(
                &a,
                enumerated(&["f0.txt", "f1.txt", "f2.txt"]).as_ref(),
                DEFAULT_DELETE_THRESHOLDS,
            ),
        );
        assert!(lines[0].starts_with("This restore will DELETE 3 file(s), 7 bytes"));
        assert!(!lines.iter().any(|l| l.contains("!! ")));
    }

    #[test]
    fn every_safety_field_renders_never_silent() {
        let mut a = announcement(1, 3);
        a.relinks.push("link.txt".to_string());
        a.emptied_dirs.push("husk".to_string());
        a.kept_dirs.push(("keptdir".to_string(), 2));
        a.gone_deletes.push("vanished.txt".to_string());
        a.escaped_deletes
            .push(("out.txt".into(), "/elsewhere/out.txt".into()));
        a.boundary_escaped_deletes.push((
            "inb.txt".into(),
            ".git".into(),
            "/work/.git/inb.txt".into(),
        ));
        a.directory_collisions.push("nowdir.txt".to_string());
        a.orphan_staging
            .push("write-beef-0123456789abcdef.tmp".to_string());
        a.blocked_writes.push(BlockedWrite {
            path: "collide.txt".into(),
            resolved: "/work/collide.txt".into(),
        });
        a.write_refused.push(crate::announce::RefusedWrite {
            path: "protected.txt".into(),
            kind: crate::announce::RefusalKind::Boundary {
                boundary: ".git".into(),
                resolved: "/work/.git/protected.txt".into(),
            },
        });
        a.root_override = Some(RootOverride {
            expected_root_id: "0123456789abcdef0123456789abcdef".into(),
            actual_root_id: "fedcba9876543210fedcba9876543210".into(),
        });
        let assessment = assess_delete_set(
            &a,
            enumerated(&["f0.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        let lines = render_announcement(&a, &assessment);
        for needle in [
            "Restoring 0 new file(s), 1 link(s)",
            "  remove husk/",
            "  keep keptdir/ — 2 entries not part of this checkpoint remain",
            "-- vanished.txt is already gone",
            "!! out.txt now resolves OUTSIDE the root",
            "!! inb.txt now resolves INSIDE a protected boundary (.git:",
            "!! nowdir.txt is now a DIRECTORY",
            "-- write-beef-0123456789abcdef.tmp is a leftover",
            "is a DIRECTORY where the checkpoint records a file",
            "!! protected.txt now resolves INSIDE a protected boundary (.git)",
            "!! DIFFERENT ROOT: this checkpoint was captured for another directory (0123456789ab",
        ] {
            assert!(
                lines.iter().any(|l| l.contains(needle)),
                "never silent — missing {needle:?} in {lines:?}"
            );
        }
    }
}

#[cfg(test)]
mod describe_tests {
    use super::LiveTreeAuthority;
    use crate::announce::*;
    use crate::describe::*;

    fn authority(root: &std::path::Path) -> LiveTreeAuthority {
        let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
        LiveTreeAuthority::from_rooted(rooted, root).unwrap()
    }

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ckpt-desc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        sha2::Digest::update(&mut h, bytes);
        format!("{:x}", sha2::Digest::finalize(h))
    }

    #[test]
    fn delete_walker_types_every_non_ok_row_on_the_announcement() {
        let dir = temp("del");
        std::fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        std::fs::write(dir.join("a.txt"), b"12345").unwrap();
        std::fs::write(dir.join("write-1-fedcba9876543210.tmp"), b"litter").unwrap();
        let auth = authority(&dir);
        let paths = vec![
            "a.txt".to_string(),
            "gone.txt".to_string(),
            ".git/hooks/x".to_string(),
            "write-1-fedcba9876543210.tmp".to_string(),
        ];
        let a = describe_delete_set(&auth, "/work", &paths, None, &[]);
        // Orphans ARE resolved targets (they get deleted) AND named as ours.
        assert_eq!(a.count(), 2);
        assert_eq!(a.total_bytes(), 5 + 6);
        // Typed rows, each in its OWN field — nothing hides in a generic
        // blocked vector the renderer cannot speak.
        assert_eq!(a.gone_deletes, vec!["gone.txt".to_string()]);
        assert_eq!(
            a.boundary_escaped_deletes[0].1, ".git",
            "boundary row names its boundary"
        );
        // Orphan staging filtered from RESOLVED targets, named as ours.
        assert_eq!(
            a.orphan_staging,
            vec!["write-1-fedcba9876543210.tmp".to_string()]
        );
        assert!(a.deletes.iter().any(|d| d.path.ends_with(".tmp")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_entry_parse_typed_and_strict() {
        use checkpoint_format::parse_json;
        // Frozen link shape: NO hash, NO size (files-lane.mjs:220).
        let v = parse_json(r#"{"path":"lnk","kind":"link","target":"../real"}"#).unwrap();
        match ManifestEntry::parse(&v).unwrap() {
            ManifestEntry::Link { path, target } => {
                assert_eq!((path.as_str(), target.as_str()), ("lnk", "../real"));
            }
            other => panic!("expected link, got {other:?}"),
        }
        // File shape carries hash/size/mode.
        let v = parse_json(
            r#"{"path":"f","kind":"file","size":3,"hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","mode":420}"#,
        )
        .unwrap();
        match ManifestEntry::parse(&v).unwrap() {
            ManifestEntry::File { size, mode, .. } => {
                assert_eq!((size, mode), (3, Some(420)));
            }
            other => panic!("expected file, got {other:?}"),
        }
        // INVALID ENTRIES REFUSE — they never vanish through Option.
        for bad in [
            r#"{"path":"u","kind":"socket"}"#,
            r#"{"path":"n","kind":"file","size":-5,"hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            r#"{"path":"h","kind":"file","size":1,"hash":"XYZ"}"#,
            r#"{"path":"h","kind":"file","size":1,"hash":"0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            r#"{"path":"l","kind":"link"}"#,
            r#"{"path":"l","kind":"file","hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            // STRICT MODE: negative or oversized claims refuse, never wrap.
            r#"{"path":"m","kind":"file","size":1,"mode":-7,"hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            r#"{"path":"m","kind":"file","size":1,"mode":100000,"hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
        ] {
            let v = parse_json(bad).unwrap();
            assert!(ManifestEntry::parse(&v).is_err(), "must refuse: {bad}");
        }
    }

    #[test]
    fn write_classifier_keys_relink_on_manifest_kind() {
        let dir = temp("wr2");
        std::fs::create_dir_all(&dir).unwrap();
        let content = b"hello";
        let h = sha(content);
        std::fs::write(dir.join("exists.txt"), content).unwrap();
        std::fs::create_dir_all(dir.join("blocker")).unwrap();
        #[cfg(unix)]
        {
            // A destination LINK where the checkpoint records a FILE:
            // an overwrite of the link (bytes at risk = its lstat len),
            // NOT a relink.
            std::os::unix::fs::symlink("/etc/hostname", dir.join("over-link")).unwrap();
        }
        let auth = authority(&dir);
        #[cfg_attr(not(unix), allow(unused_mut))]
        // the mutation arm is unix-only (over-link rewrite)
        let mut entries = vec![
            ManifestEntry::File {
                path: "exists.txt".into(),
                digest: h.clone(),
                size: 5,
                mode: None,
            },
            ManifestEntry::File {
                path: "fresh.txt".into(),
                digest: "0".repeat(64),
                size: 1,
                mode: None,
            },
            ManifestEntry::File {
                path: "blocker".into(),
                digest: "0".repeat(64),
                size: 0,
                mode: None,
            },
            // MANIFEST link standing where a real file exists: Relink.
            ManifestEntry::Link {
                path: "exists.txt".into(),
                target: "../real".into(),
            },
            #[cfg(unix)]
            ManifestEntry::File {
                path: "over-link".into(),
                digest: "0".repeat(64),
                size: 7,
                mode: None,
            },
        ];
        let desc = describe_write_set(&auth, &entries, None, &[], &[], &[]).unwrap();
        assert_eq!(desc.creates, vec!["fresh.txt".to_string()]);
        assert_eq!(desc.verified_count, 1);
        assert_eq!(desc.blocked_writes.len(), 1);
        assert_eq!(desc.blocked_writes[0].path, "blocker");
        // Relink comes from the MANIFEST kind, unconditionally.
        assert_eq!(desc.relinks.len(), 1);
        let classes: Vec<_> = desc
            .classified
            .iter()
            .map(|c| (&c.class, c.is_link))
            .collect();
        assert!(classes.contains(&(&WriteClass::Relink, true)));
        #[cfg(unix)]
        {
            let link_overwrite = desc
                .overwrites
                .iter()
                .find(|o| o.path == "over-link")
                .expect("dest link under file entry is an OVERWRITE");
            assert!(link_overwrite.is_link);
            assert!(
                link_overwrite.bytes_at_risk < 100,
                "link lstat len, not target bytes"
            );
            let _ = &mut entries;
        }
        let divergent: Vec<_> = desc
            .classified
            .iter()
            .filter(|c| c.class == WriteClass::Divergent)
            .collect();
        assert_eq!(divergent.len(), if cfg!(unix) { 1 } else { 0 });
        assert!(desc.write_refused.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_refused_target_never_aborts_the_description() {
        // RE-REVIEW CORRECTION: errors used to abort the whole description
        // with `?`. Each target classifies INDEPENDENTLY; the failure keeps
        // its TYPED checkpoint error in a cannot-tell row while the other
        // entries are still described and verified beside it.
        #[cfg(unix)]
        {
            let dir = temp("abort");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("good.txt"), b"ok").unwrap();
            let outside =
                std::env::temp_dir().join(format!("ckpt-abort-out-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&outside);
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("swap")).unwrap();
            let auth = authority(&dir);
            let entries = vec![
                ManifestEntry::File {
                    path: "swap/deep.txt".into(),
                    digest: sha(b"x"),
                    size: 1,
                    mode: None,
                },
                ManifestEntry::File {
                    path: "good.txt".into(),
                    digest: sha(b"ok"),
                    size: 2,
                    mode: None,
                },
            ];
            let desc = describe_write_set(&auth, &entries, None, &[], &[], &[]).unwrap();
            assert_eq!(desc.creates.len(), 0);
            // good.txt verified BESIDE the refused one.
            assert_eq!(desc.verified_count, 1);
            assert_eq!(desc.write_refused.len(), 1);
            match &desc.write_refused[0].kind {
                RefusalKind::StructuralRefusal(err) => {
                    assert_eq!(err.code, "fs/type-mismatch");
                }
                other => panic!("expected structural refusal, got {other:?}"),
            }
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&outside);
        }
    }

    #[test]
    fn typed_intent_state_machine_and_byte_parity() {
        let dir = temp("intent");
        assert_eq!(inspect_intent(&dir).unwrap(), RestoreInspection::None);

        let intent = RestoreIntent {
            phase: RestorePhase::Rescued,
            root: "/work/tree".into(),
            root_id: "rootid-123456".into(),
            rescue_ref: "pre-main-0817".into(),
            rescue_head: None,
            announced: AnnouncedTotals {
                count: 2,
                total_bytes: 10,
                overwrite_count: 1,
                overwrite_bytes: 40,
            },
            confirmed_unusual: false,
            unusual_reasons: vec![],
            planned_deletes: vec!["a.txt".into(), "b.txt".into()],
            planned_writes: vec!["c.txt".into()],
            plan_digest: Some("0".repeat(64)),
            started_at: "2026-08-24T00:00:00Z".into(),
            finished_at: None,
        };
        record_intent(&dir, &intent).unwrap();

        // BYTE PARITY WITH THE FROZEN ORACLE: JSON.stringify(intent,null,2)+"\n".
        let expected = concat!(
            "{\n",
            "  \"record_type\": \"checkpoint-restore-intent\",\n",
            "  \"root\": \"/work/tree\",\n",
            "  \"root_id\": \"rootid-123456\",\n",
            "  \"rescue_ref\": \"pre-main-0817\",\n",
            "  \"rescue_head\": null,\n",
            "  \"phase\": \"rescued\",\n",
            "  \"announced\": {\n",
            "    \"count\": 2,\n",
            "    \"total_bytes\": 10,\n",
            "    \"overwrite_count\": 1,\n",
            "    \"overwrite_bytes\": 40\n",
            "  },\n",
            "  \"confirmed_unusual\": false,\n",
            "  \"unusual_reasons\": [],\n",
            "  \"planned_deletes\": [\n",
            "    \"a.txt\",\n",
            "    \"b.txt\"\n",
            "  ],\n",
            "  \"planned_writes\": [\n",
            "    \"c.txt\"\n",
            "  ],\n",
            "  \"plan_digest\": \"0000000000000000000000000000000000000000000000000000000000000000\",\n",
            "  \"started_at\": \"2026-08-24T00:00:00Z\"\n",
            "}\n",
        );
        let raw = std::fs::read(dir.join("restore-intent.json")).unwrap();
        assert_eq!(String::from_utf8_lossy(&raw), expected, "byte parity");

        // Readable non-complete = INCOMPLETE: blocks a fresh restore.
        match inspect_intent(&dir).unwrap() {
            RestoreInspection::Incomplete(i) => {
                assert_eq!(i.phase, RestorePhase::Rescued);
                assert_eq!(i.rescue_ref, "pre-main-0817");
                assert_eq!(i.announced.overwrite_bytes, 40);
                assert!(RestoreInspection::Incomplete(i.clone()).blocks_fresh_restore());
            }
            other => panic!("expected incomplete, got {other:?}"),
        }

        // Complete reads as Complete (finished_at appended last).
        std::fs::write(
            dir.join("restore-intent.json"),
            concat!(
                "{\n",
                "  \"record_type\": \"checkpoint-restore-intent\",\n",
                "  \"root\": \"/work/tree\",\n",
                "  \"root_id\": \"rootid-123456\",\n",
                "  \"rescue_ref\": \"pre-main-0817\",\n",
                "  \"rescue_head\": null,\n",
                "  \"phase\": \"complete\",\n",
                "  \"announced\": {\n",
                "    \"count\": 2,\n",
                "    \"total_bytes\": 10,\n",
                "    \"overwrite_count\": 1,\n",
                "    \"overwrite_bytes\": 40\n",
                "  },\n",
                "  \"confirmed_unusual\": false,\n",
                "  \"unusual_reasons\": [],\n",
                "  \"planned_deletes\": [\n",
                "    \"a.txt\",\n",
                "    \"b.txt\"\n",
                "  ],\n",
                "  \"planned_writes\": [\n",
                "    \"c.txt\"\n",
                "  ],\n",
                "  \"plan_digest\": \"0000000000000000000000000000000000000000000000000000000000000000\",\n",
                "  \"started_at\": \"2026-08-24T00:00:00Z\",\n",
                "  \"finished_at\": \"2026-08-24T01:00:00Z\"\n",
                "}\n",
            ),
        )
        .unwrap();
        match inspect_intent(&dir).unwrap() {
            RestoreInspection::Complete(i) => {
                assert_eq!(i.finished_at.as_deref(), Some("2026-08-24T01:00:00Z"));
                assert!(!RestoreInspection::Complete(i).blocks_fresh_restore());
            }
            other => panic!("expected complete, got {other:?}"),
        }

        // Malformed bytes are an EXPLICIT unreadable diagnosis.
        std::fs::write(dir.join("restore-intent.json"), br#"{"phase":"#).unwrap();
        assert!(matches!(
            inspect_intent(&dir).unwrap(),
            RestoreInspection::Unreadable { .. }
        ));

        // An unknown phase refuses to become an intent.
        std::fs::write(
            dir.join("restore-intent.json"),
            b"{\"record_type\":\"checkpoint-restore-intent\",\"phase\":\"halfway\"}",
        )
        .unwrap();
        assert!(matches!(
            inspect_intent(&dir).unwrap(),
            RestoreInspection::Unreadable { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unmeasurable_delete_target_is_named_never_dropped() {
        // RE-REVIEW #3: a symlinked ANCESTOR is CannotTell through the
        // handle — the ceremony must NAME it, never silently drop it.
        #[cfg(unix)]
        {
            let dir = temp("cantell-del");
            std::fs::create_dir_all(&dir).unwrap();
            let outside =
                std::env::temp_dir().join(format!("ckpt-cantell-out-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&outside);
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("swap")).unwrap();
            let auth = authority(&dir);
            let a = describe_delete_set(
                &auth,
                "/work",
                &["swap/deep.txt".to_string(), "real.txt".to_string()],
                None,
                &[],
            );
            assert_eq!(a.cannot_tell_deletes.len(), 1);
            let (path, err) = &a.cannot_tell_deletes[0];
            assert_eq!(path, "swap/deep.txt");
            assert_eq!(err.code, "fs/type-mismatch");
            assert!(a.deletes.is_empty());
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&outside);
        }
    }

    #[test]
    fn write_description_enforces_boundaries_and_plan_known_rows() {
        use crate::announce::*;
        let dir = temp("bounds");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/config"), b"x").unwrap();
        std::fs::write(dir.join("plain.txt"), b"y").unwrap();
        let auth = authority(&dir);
        let entries = vec![
            ManifestEntry::File {
                path: ".git/config".into(),
                digest: sha(b"x"),
                size: 1,
                mode: None,
            },
            ManifestEntry::File {
                path: "store-file".into(),
                digest: sha(b"y"),
                size: 1,
                mode: None,
            },
        ];
        // Plan-KNOWN inert row is carried through as a plan fact; the .git
        // entry hits the RUNTIME boundary check as a structural refusal.
        let desc = describe_write_set(&auth, &entries, None, &[], &[], &[]).unwrap();
        assert_eq!(desc.write_refused.len(), 1);
        match &desc.write_refused[0].kind {
            RefusalKind::Boundary { boundary, .. } => assert_eq!(boundary, ".git"),
            other => panic!("expected boundary refusal, got {other:?}"),
        }
        // The plain file beside it still classifies normally.
        assert_eq!(
            desc.relinks.len() + desc.verified_count + desc.overwrites.len() + desc.creates.len(),
            1
        );

        // PLAN rows: protected/inert are distinct facts, rendered separately.
        let protected = vec![("gone-prot.txt".to_string(), ".git".to_string())];
        let inert = vec![(
            "inert.txt".to_string(),
            "boundary now covers it".to_string(),
        )];
        let entries2 = vec![
            ManifestEntry::File {
                path: "inert.txt".into(),
                digest: sha(b"z"),
                size: 1,
                mode: None,
            },
            ManifestEntry::File {
                path: "plain2.txt".into(),
                digest: sha(b"w"),
                size: 1,
                mode: None,
            },
        ];
        let mut a = Announcement::default();
        let d2 = describe_write_set(&auth, &entries2, None, &[], &protected, &inert).unwrap();
        d2.apply_to(&mut a);
        assert_eq!(a.inert_by_boundary, inert);
        assert_eq!(a.protected_by_boundary, protected);
        // Inert entry was NOT classified as a write.
        assert!(!a.creates.iter().any(|p| p == "inert.txt"));
        assert!(!a.overwrites.iter().any(|o| o.path == "inert.txt"));
        // Renderer speaks both facts in their frozen voices.
        let lines =
            render_announcement(&a, &assess_delete_set(&a, None, DEFAULT_DELETE_THRESHOLDS));
        assert!(lines.iter().any(|l| l.contains(
            "-- skipped: protected boundary — gone-prot.txt will NOT be deleted (.git)"
        )));
        assert!(lines.iter().any(|l| l.contains(
            "-- skipped: protected boundary — inert.txt is in the manifest but will NOT be written"
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_intent_evidence_reads_unreadable_not_invented() {
        // RE-REVIEW #3: missing totals/arrays/booleans or phase-
        // inconsistent timestamps must NEVER become a valid intent with
        // invented safety facts.
        let base = |body: String| -> String { format!("{{\n{}\n}}\n", body) };
        let record_field = "\"record_type\": \"checkpoint-restore-intent\"";
        let full_ok = [
            record_field.to_string(),
            "\"root\": \"/w\"".into(),
            "\"root_id\": \"rid\"".into(),
            "\"rescue_ref\": \"r1\"".into(),
            "\"rescue_head\": null".into(),
            "\"phase\": \"deleting\"".into(),
            "\"announced\": {\"count\":1,\"total_bytes\":2,\"overwrite_count\":0,\"overwrite_bytes\":0}".into(),
            "\"confirmed_unusual\": true".into(),
            "\"unusual_reasons\": [\"count-over-threshold\"]".into(),
            "\"planned_deletes\": [\"a\"]".into(),
            "\"planned_writes\": []".into(),
            "\"started_at\": \"t\"".into(),
        ];
        let write = |body: &str| {
            let dir = temp("intent-dmg");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("restore-intent.json"), body.as_bytes()).unwrap();
            let out = inspect_intent(&dir).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            out
        };

        // The well-formed baseline reads INCOMPLETE and BLOCKS fresh restores.
        let ok_body = full_ok.join(",\n");
        match write(&base(ok_body.clone())) {
            RestoreInspection::Incomplete(_) => {}
            other => panic!("baseline should be incomplete, got {other:?}"),
        }

        // Absent announced totals -> Unreadable.
        let no_announced: Vec<String> = full_ok
            .iter()
            .filter(|l| !l.starts_with("\"announced\""))
            .cloned()
            .collect();
        assert!(matches!(
            write(&base(no_announced.join(",\n"))),
            RestoreInspection::Unreadable { .. }
        ));
        // Negative total -> Unreadable.
        let neg = base(format!(
            "{}, \"announced\": {{\"count\":-1,\"total_bytes\":2,\"overwrite_count\":0,\"overwrite_bytes\":0}}",
            ok_body.replace(",\"planned_writes\": []", "")
        ));
        assert!(matches!(write(&neg), RestoreInspection::Unreadable { .. }));
        // Non-string array member -> Unreadable.
        let bad_arr =
            base(ok_body.replace("\"planned_deletes\": [\"a\"]", "\"planned_deletes\": [3]"));
        assert!(matches!(
            write(&bad_arr),
            RestoreInspection::Unreadable { .. }
        ));
        // Missing confirmed_unusual -> Unreadable.
        let no_confirmed: Vec<String> = full_ok
            .iter()
            .filter(|l| !l.starts_with("\"confirmed_unusual\""))
            .cloned()
            .collect();
        assert!(matches!(
            write(&base(no_confirmed.join(",\n"))),
            RestoreInspection::Unreadable { .. }
        ));
        // Complete WITHOUT finished_at -> Unreadable.
        let complete_no_finish =
            base(ok_body.replace("\"phase\": \"deleting\"", "\"phase\": \"complete\""));
        assert!(matches!(
            write(&complete_no_finish),
            RestoreInspection::Unreadable { .. }
        ));
        // Non-complete WITH finished_at -> Unreadable.
        let with_finish = base(format!("{ok_body}, \"finished_at\": \"t2\""));
        assert!(matches!(
            write(&with_finish),
            RestoreInspection::Unreadable { .. }
        ));
        // AND: an UNREADABLE record blocks a fresh restore too (strengthened
        // over frozen JS): starting fresh could overwrite the only recovery
        // evidence.
        assert!(RestoreInspection::Unreadable { reason: "x".into() }.blocks_fresh_restore());
    }

    #[test]
    fn parent_swap_between_metadata_and_hash_is_structural_not_content() {
        #[cfg(unix)]
        use crate::describe::measure_content;
        #[cfg(unix)]
        {
            let dir = temp("race");
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            let bytes = b"stable-bytes";
            std::fs::write(dir.join("sub/file.txt"), bytes).unwrap();
            let outside =
                std::env::temp_dir().join(format!("ckpt-race-out-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&outside);
            std::fs::create_dir_all(&outside).unwrap();

            // Deterministic race: observe FIRST (metadata sees a regular
            // file), THEN swap the parent to a symlink, THEN measure.
            let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
            let meta = rooted.metadata("sub/file.txt").unwrap().unwrap();
            assert!(matches!(meta.kind, checkpoint_fs::backend::EntryKind::File));

            std::fs::remove_dir_all(dir.join("sub")).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("sub")).unwrap();

            match measure_content(&rooted, "sub/file.txt", &sha(bytes)) {
                Err(crate::describe::MeasurementFailure::Structural(err)) => {
                    assert_eq!(err.code, "fs/type-mismatch");
                }
                other => panic!("expected structural refusal after swap, got {other:?}"),
            }

            // Control: an unreadable REGULAR file stays CONTENT uncertainty.
            let dir2 = temp("race-content");
            std::fs::create_dir_all(&dir2).unwrap();
            std::fs::write(dir2.join("locked.bin"), b"secret").unwrap();
            let rooted2 = checkpoint_fs::PlatformRootedDir::open(&dir2).unwrap();
            let mut perms = std::fs::metadata(dir2.join("locked.bin"))
                .unwrap()
                .permissions();
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o000);
            std::fs::set_permissions(dir2.join("locked.bin"), perms).unwrap();
            match measure_content(&rooted2, "locked.bin", &sha(b"secret")) {
                Err(crate::describe::MeasurementFailure::Content(_)) => {}
                other => panic!("expected content uncertainty, got {other:?}"),
            }
            // restore permissions so cleanup works
            let mut perms = std::fs::metadata(dir2.join("locked.bin"))
                .unwrap()
                .permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(dir2.join("locked.bin"), perms).ok();

            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&dir2);
            let _ = std::fs::remove_dir_all(&outside);
        }
    }

    #[test]
    fn leaf_vanishing_between_metadata_and_hash_is_not_content() {
        use crate::describe::{measure_content, MeasurementFailure};
        // RE-REVIEW #5, deterministic: metadata sees a regular file, the
        // leaf is removed before hashing -> measure_content must NOT
        // return Content (no stale bytes-at-risk, no "will be written").
        // Vanished reclassifies as FreshCreate semantics.
        let dir = temp("race-vanish");
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = b"about-to-vanish";
        let digest = sha(bytes);
        std::fs::write(dir.join("leaf.bin"), bytes).unwrap();
        let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
        // Step 1: observation sees a regular file.
        let meta = rooted.metadata("leaf.bin").unwrap().unwrap();
        assert!(matches!(meta.kind, checkpoint_fs::backend::EntryKind::File));
        // Step 2: the leaf disappears before hashing.
        std::fs::remove_file(dir.join("leaf.bin")).unwrap();
        // Step 3: measurement must speak the truth about what stands there.
        match measure_content(&rooted, "leaf.bin", &digest) {
            Err(MeasurementFailure::Vanished) => {}
            other => panic!("expected vanished, got {other:?}"),
        }
        // And the whole parent chain gone reads Vanished too.
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/x"), b"y").unwrap();
        std::fs::remove_dir_all(dir.join("d")).unwrap();
        assert!(matches!(
            measure_content(&rooted, "d/x", &sha(b"y")),
            Err(MeasurementFailure::Vanished)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inconsistent_intent_construction_never_reaches_disk() {
        // RE-REVIEW #4: the WRITE side validates too — Complete without
        // finished_at, or Rescued with one, is refused before any bytes
        // land.
        let dir = temp("intent-write");
        let base = RestoreIntent {
            phase: RestorePhase::Rescued,
            root: "/w".into(),
            root_id: "rid".into(),
            rescue_ref: "r1".into(),
            rescue_head: None,
            announced: AnnouncedTotals::default(),
            confirmed_unusual: false,
            unusual_reasons: vec![],
            planned_deletes: vec![],
            planned_writes: vec![],
            plan_digest: None,
            started_at: "t".into(),
            finished_at: None,
        };
        let mut complete_none = base.clone();
        complete_none.phase = RestorePhase::Complete;
        assert!(record_intent(&dir, &complete_none).is_err());
        assert!(!dir.join("restore-intent.json").exists());

        let mut rescued_some = base.clone();
        rescued_some.finished_at = Some("t2".into());
        assert!(record_intent(&dir, &rescued_some).is_err());
        assert!(!dir.join("restore-intent.json").exists());

        // Consistent states still record fine.
        record_intent(&dir, &base).unwrap();
        assert!(dir.join("restore-intent.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_utf8_intent_bytes_read_unreadable() {
        // RE-REVIEW #4: from_utf8_lossy could smuggle U+FFFD through
        // parsing and validation. Strict decoding makes it Unreadable.
        let dir = temp("intent-utf8");
        std::fs::create_dir_all(&dir).unwrap();
        let mut raw = br#"{"record_type":"checkpoint-restore-intent","root":"/work/""#.to_vec();
        raw.extend([0xFF, 0xFE]); // invalid UTF-8 inside the root string
        raw.extend(b"tree\",\"root_id\":\"rid\"}");
        std::fs::write(dir.join("restore-intent.json"), raw).unwrap();
        match inspect_intent(&dir).unwrap() {
            RestoreInspection::Unreadable { reason } => {
                assert!(reason.contains("UTF-8"), "{reason}");
            }
            other => panic!("expected unreadable, got {other:?}"),
        }
        assert!(inspect_intent(&dir).unwrap().blocks_fresh_restore());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn composition_transfers_every_measurement_into_the_announcement() {
        let dir = temp("compose");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kept.txt"), b"same-bytes-here").unwrap();
        std::fs::create_dir_all(dir.join("husk")).unwrap();
        std::fs::write(dir.join("husk/doomed.txt"), b"x").unwrap();
        std::fs::write(dir.join("husk/also-gone.txt"), b"y").unwrap();
        let auth = authority(&dir);
        let mut announcement = describe_delete_set(
            &auth,
            "/work",
            &[
                "husk/doomed.txt".to_string(),
                "husk/also-gone.txt".to_string(),
            ],
            None,
            &[],
        );
        let entries = vec![ManifestEntry::File {
            path: "kept.txt".into(),
            digest: sha(b"same-bytes-here"),
            size: 15,
            mode: None,
        }];
        let wd = describe_write_set(&auth, &entries, None, &[], &[], &[]).unwrap();
        wd.apply_to(&mut announcement);
        let report =
            derive_emptied_directories(&auth, &announcement.delete_paths(), &entries).unwrap();
        apply_emptied_report(&report, &mut announcement);
        assert_eq!(announcement.verified_count, 1);
        assert_eq!(announcement.emptied_dirs, vec!["husk".to_string()]);
        let lines = render_announcement(
            &announcement,
            &assess_delete_set(&announcement, None, DEFAULT_DELETE_THRESHOLDS),
        );
        // The renderer can speak every field because composition moved them in.
        assert!(lines.iter().any(|l| l.contains("1 already match")));
        assert!(lines.iter().any(|l| l.contains("remove husk/")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod emptied_tests {
    use super::LiveTreeAuthority;
    use crate::announce::ManifestEntry;
    use crate::describe::derive_emptied_directories;

    fn authority(root: &std::path::Path) -> LiveTreeAuthority {
        let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
        LiveTreeAuthority::from_rooted(rooted, root).unwrap()
    }

    #[test]
    fn emptied_dirs_derive_from_real_reads_not_plan_guesses() {
        let dir = std::env::temp_dir().join(format!("ckpt-emptied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("inner/leaf")).unwrap();
        std::fs::write(dir.join("inner/leaf/doomed.txt"), b"x").unwrap();
        std::fs::write(dir.join("inner/keeper.txt"), b"y").unwrap();
        std::fs::create_dir_all(dir.join("emptyline/leaf")).unwrap();
        std::fs::write(dir.join("emptyline/leaf/gone.txt"), b"z").unwrap();
        let auth = authority(&dir);
        let doomed = vec![
            "inner/leaf/doomed.txt".to_string(),
            "emptyline/leaf/gone.txt".to_string(),
        ];
        let (emptied, kept) = derive_emptied_directories(&auth, &doomed, &[]).unwrap();
        assert!(
            emptied.contains(&"inner/leaf".to_string()),
            "leaf empties: {emptied:?}"
        );
        assert!(emptied.contains(&"emptyline/leaf".to_string()));
        // inner KEEPS keeper.txt — named with the count.
        let kept_inner = kept.iter().find(|(d, _)| d == "inner").expect("inner kept");
        assert_eq!(kept_inner.1, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_survivor_prevents_husk_announcement() {
        // ORACLE LAW: a directory holding a manifest entry is never a husk —
        // the restore writes it back underneath the deletes.
        let dir = std::env::temp_dir().join(format!("ckpt-survives-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/old.txt"), b"x").unwrap();
        let auth = authority(&dir);
        let doomed = vec!["sub/old.txt".to_string()];
        let survivors = vec![ManifestEntry::File {
            path: "sub/new.txt".into(),
            digest: "0".repeat(64),
            size: 1,
            mode: None,
        }];
        let (emptied, _) = derive_emptied_directories(&auth, &doomed, &survivors).unwrap();
        assert!(emptied.is_empty(), "survivor keeps sub alive: {emptied:?}");
        // And without the survivor it empties again.
        let (emptied, _) = derive_emptied_directories(&auth, &doomed, &[]).unwrap();
        assert_eq!(emptied, vec!["sub".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_sibling_parent_is_disjoint_kept_or_emptied_never_both() {
        // p/a/file and p/b/file both doomed: ONE pass over pre-collected
        // candidates decides p exactly once.
        let dir = std::env::temp_dir().join(format!("ckpt-sibs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("p/a")).unwrap();
        std::fs::create_dir_all(dir.join("p/b")).unwrap();
        std::fs::write(dir.join("p/a/file"), b"x").unwrap();
        std::fs::write(dir.join("p/b/file"), b"y").unwrap();
        std::fs::write(dir.join("p/keeper"), b"z").unwrap();
        let auth = authority(&dir);
        let doomed = vec!["p/a/file".to_string(), "p/b/file".to_string()];
        let (emptied, kept) = derive_emptied_directories(&auth, &doomed, &[]).unwrap();
        assert!(emptied.iter().all(|e| e != "p"), "p keeps a child");
        assert_eq!(
            kept.iter().filter(|(d, _)| d == "p").count(),
            1,
            "p appears exactly once among kept: {kept:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
