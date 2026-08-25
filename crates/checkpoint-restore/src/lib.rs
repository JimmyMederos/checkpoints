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
pub mod resolve;
pub mod write;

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
/// borrowing let the token outlive it; non-Unix now FAILS CLOSED — Gate 4
/// is cross-platform and unavailable identity verification never accepts.)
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
        #[cfg(not(unix))]
        {
            // FAIL CLOSED: platform identity verification is not
            // implemented yet, so acquisition NEVER accepts. A handle for
            // directory A plus a claim for directory B must not mint
            // authority for B (exit-review round 3).
            let _ = (meta, identity);
            return Err(std::io::Error::other(
                "live-tree authority: root identity verification is unimplemented on this platform; refusing to mint (fail closed)",
            ));
        }
        #[allow(unreachable_code)]
        Ok(LiveTreeAuthority {
            root_real,
            identity,
            rooted,
        })
    }

    /// The REAL root this authority resolves to.
    pub fn root_real(&self) -> &Path {
        &self.root_real
    }

    /// The OWNED rooted handle — the ONLY route to mutation. Crate-internal:
    /// readers outside never see it, so they cannot route through it.
    pub(crate) fn rooted(&self) -> &PlatformRootedDir {
        &self.rooted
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
    use std::path::PathBuf;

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
        match resolve_for_unlink(&auth, "inner/secret.txt", None, &[]).unwrap() {
            UnlinkResolution::Escaped { .. } => {}
            other => panic!("expected escaped, got {other:?}"),
        }
        // The link AT the target itself is unlinked AS A LINK (ok, is_link).
        std::os::unix::fs::symlink("/definitely/elsewhere", t.0.join("inner2-link")).unwrap();
        match resolve_for_unlink(&auth, "inner2-link", None, &[]).unwrap() {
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
            resolve_for_unlink(&auth, "missing.txt", None, &[]).unwrap(),
            UnlinkResolution::Gone
        ));
        assert!(matches!(
            resolve_for_unlink(&auth, "inner", None, &[]).unwrap(),
            UnlinkResolution::Directory { .. }
        ));
        match resolve_for_unlink(&auth, "f.txt", None, &[]).unwrap() {
            UnlinkResolution::Ok { size, is_link, .. } => {
                assert_eq!(size, 5);
                assert!(!is_link);
            }
            other => panic!("expected ok, got {other:?}"),
        }
        // Protected: .git segment anywhere under the root.
        std::fs::create_dir_all(t.0.join(".git/hooks")).unwrap();
        assert!(matches!(
            resolve_for_unlink(&auth, ".git/hooks/pre-commit", None, &[]).unwrap(),
            UnlinkResolution::Protected { boundary, .. } if boundary == ".git"
        ));
        // Protected: store root boundary (real-resolved).
        let store = t.0.join("mystore");
        std::fs::create_dir_all(&store).unwrap();
        let store_real = std::fs::canonicalize(&store).unwrap();
        assert!(matches!(
            resolve_for_unlink(&auth, "mystore/x", Some(store_real.as_path()), &[])
                .unwrap(),
            UnlinkResolution::Protected { boundary, .. } if boundary == "checkpoint-store"
        ));
    }
}

#[cfg(test)]
mod write_tests {
    use super::write::*;
    use super::*;
    use std::path::PathBuf;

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
mod announce_tests {
    use crate::announce::*;

    fn announcement(count: u64, bytes: u64) -> Announcement {
        Announcement {
            root: "/work".to_string(),
            creates: vec![],
            verified: 0,
            verified_count: 0,
            emptied_dirs: vec![],
            kept_dirs: vec![],
            relinks: vec![],
            dir_collisions: vec![],
            refused_writes: vec![],
            root_override: None,
            deletes: (0..count)
                .map(|i| DeleteRow {
                    path: format!("f{i}.txt"),
                    size: if i == 0 { bytes } else { 0 },
                    is_link: false,
                })
                .collect(),
            overwrites: vec![],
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
    fn orphan_staging_is_named_but_not_escalated_as_user_data() {
        let mut a = announcement(2, 10);
        a.deletes.push(DeleteRow {
            path: "write-1234-abcd.tmp".to_string(),
            size: 999,
            is_link: false,
        });
        let assessment = assess_delete_set(
            &a,
            enumerated(&["f0.txt", "f1.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        assert_eq!(assessment.never_captured, Vec::<String>::new());
        assert_eq!(
            assessment.orphan_staging,
            vec!["write-1234-abcd.tmp".to_string()]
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
            new_size: 9,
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
            .any(|l| l.starts_with("!! UNUSUAL: never-captured-unknowable")));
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
}

#[cfg(test)]
mod describe_tests {
    use super::LiveTreeAuthority;
    use crate::describe::*;

    #[test]
    fn delete_walker_measures_through_the_handle() {
        let dir = std::env::temp_dir().join(format!("ckpt-desc-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        std::fs::write(dir.join("a.txt"), b"12345").unwrap();
        let auth = {
            let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
            LiveTreeAuthority::from_rooted(rooted, &dir).unwrap()
        };
        let paths = vec!["a.txt".to_string(), "gone.txt".to_string()];
        let (announcement, blocked) = describe_delete_set(&auth, "/work", &paths, None, &[]);
        assert_eq!(announcement.count(), 1);
        assert_eq!(announcement.total_bytes(), 5);
        assert_eq!(blocked, vec![("gone.txt".to_string(), "gone".to_string())]);
        // Boundary row: .git refuses through the handle walk too.
        let (announcement, blocked) =
            describe_delete_set(&auth, "/work", &[".git/hooks/x".to_string()], None, &[]);
        assert_eq!(announcement.count(), 0);
        assert!(blocked[0].1.starts_with("protected:"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_classifier_distinguishes_verified_divergent_create() {
        use crate::announce::*;
        use crate::describe::describe_write_set;
        let dir = std::env::temp_dir().join(format!("ckpt-desc-wr2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // exists.txt holds bytes hashing to H; fresh.txt does not exist;
        // blocker is a DIRECTORY (collision).
        let content = b"hello";
        use sha2_digest_helper::digest;
        let h = digest(content);
        std::fs::write(dir.join("exists.txt"), content).unwrap();
        std::fs::create_dir_all(dir.join("blocker")).unwrap();
        let auth = {
            let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
            LiveTreeAuthority::from_rooted(rooted, &dir).unwrap()
        };
        let entries = vec![
            ManifestEntry {
                path: "exists.txt".into(),
                is_link: false,
                digest: h,
                size: 5,
            },
            ManifestEntry {
                path: "fresh.txt".into(),
                is_link: false,
                digest: "0".repeat(64),
                size: 1,
            },
            ManifestEntry {
                path: "blocker".into(),
                is_link: false,
                digest: "0".repeat(64),
                size: 0,
            },
        ];
        let desc = describe_write_set(&auth, &entries).unwrap();
        let (refused, classified, creates, verified, overwrites) = (
            desc.refused,
            &desc.classified,
            &desc.creates,
            desc.verified_count,
            &desc.overwrites,
        );
        assert_eq!(*creates, vec!["fresh.txt".to_string()]);
        assert_eq!(verified, 1);
        assert_eq!(refused.len(), 1);
        assert!(refused[0].1.contains("directory"));
        let divergent: Vec<_> = classified
            .iter()
            .filter(|c| c.class == WriteClass::Divergent)
            .collect();
        assert_eq!(divergent.len(), 0); // exists.txt matched exactly
        assert_eq!(overwrites.len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    mod sha2_digest_helper {
        pub fn digest(bytes: &[u8]) -> String {
            use sha2::Digest;
            let mut h = sha2::Sha256::new();
            sha2::Digest::update(&mut h, bytes);
            format!("{:x}", sha2::Digest::finalize(h))
        }
    }

    #[test]
    fn typed_intent_state_machine() {
        use crate::describe::*;
        let dir = std::env::temp_dir().join(format!("ckpt-intent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(inspect_intent(&dir).unwrap(), RestoreInspection::None);

        // PARITY LAW: two-space JSON + trailing newline.
        record_intent(
            &dir,
            &RestoreIntent {
                phase: RestorePhase::Rescued,
                rescue_ref: Some("pre-main-0817".into()),
                plan_digest: None,
            },
        )
        .unwrap();
        let raw = std::fs::read(dir.join("restore-intent.json")).unwrap();
        assert!(raw.ends_with(b"\n"));
        assert!(String::from_utf8_lossy(&raw).contains("\n  \"phase\""));

        match inspect_intent(&dir).unwrap() {
            RestoreInspection::Readable(intent) => {
                assert_eq!(intent.phase, RestorePhase::Rescued);
                assert_eq!(intent.rescue_ref.as_deref(), Some("pre-main-0817"));
            }
            other => panic!("expected readable, got {other:?}"),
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
}

#[cfg(test)]
mod emptied_tests {
    use crate::describe::derive_emptied_directories;
    use crate::LiveTreeAuthority;

    #[test]
    fn emptied_dirs_derive_from_real_reads_not_plan_guesses() {
        let dir = std::env::temp_dir().join(format!("ckpt-emptied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // root/inner/leaf with only leaf's file doomed; inner keeps a keeper.
        std::fs::create_dir_all(dir.join("inner/leaf")).unwrap();
        std::fs::write(dir.join("inner/leaf/doomed.txt"), b"x").unwrap();
        std::fs::write(dir.join("inner/keeper.txt"), b"y").unwrap();
        std::fs::create_dir_all(dir.join("emptyline/leaf")).unwrap();
        std::fs::write(dir.join("emptyline/leaf/gone.txt"), b"z").unwrap();
        let auth = {
            let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
            LiveTreeAuthority::from_rooted(rooted, &dir).unwrap()
        };
        let doomed = vec![
            "inner/leaf/doomed.txt".to_string(),
            "emptyline/leaf/gone.txt".to_string(),
        ];
        let (emptied, kept) = derive_emptied_directories(&auth, &doomed).unwrap();
        assert!(
            emptied.contains(&"inner/leaf".to_string()),
            "leaf empties: {emptied:?}"
        );
        assert!(
            emptied.contains(&"emptyline/leaf".to_string()),
            "emptyline/leaf empties: {emptied:?}"
        );
        // inner KEEPS keeper.txt — named with the count, never silently removed.
        let kept_inner = kept.iter().find(|(d, _)| d == "inner").expect("inner kept");
        assert_eq!(kept_inner.1, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
