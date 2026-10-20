//! The fast directory walk (one `openat2` per multi-component open) must
//! enforce EXACTLY the containment the component-by-component walk does:
//! no symlinked component, no escape, same typed refusals, same absence
//! semantics, and no stale state between operations (nothing is cached; every
//! operation re-walks from the pinned root handle, so a renamed or swapped
//! ancestor is seen by the very next call).
//!
//! Every test runs under BOTH walk modes (`FORCE_COMPONENT_WALK` off and on).
//! The switch is process-global, so the tests serialize on one mutex.

#![cfg(target_os = "linux")]

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use checkpoint_fs::backend::std_impl::{StdDir, FORCE_COMPONENT_WALK};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, PublishOptions, StdRootedDir};
use support::TempDir;

const SENTINEL: &[u8] = b"OUTSIDE-ROOT-SENTINEL-BYTES";
const INSIDE: &[u8] = b"inside-the-root";

static MODE_LOCK: Mutex<()> = Mutex::new(());

/// Run `body` once with the fast walk and once with the forced component
/// walk, restoring the switch afterwards even on panic.
fn both_walk_modes(mut body: impl FnMut(&str)) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FORCE_COMPONENT_WALK.store(false, Ordering::SeqCst);
        }
    }
    let _serial = MODE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _reset = Reset;
    for (force, label) in [(false, "openat2"), (true, "component-loop")] {
        FORCE_COMPONENT_WALK.store(force, Ordering::SeqCst);
        body(label);
    }
}

fn outside_with_sentinel(base: &std::path::Path) -> std::path::PathBuf {
    let outside = base.join("outside");
    std::fs::create_dir_all(outside.join("b")).unwrap();
    std::fs::write(outside.join("b").join("f"), SENTINEL).unwrap();
    outside
}

fn assert_outside_untouched(outside: &std::path::Path, context: &str) {
    assert_eq!(
        std::fs::read(outside.join("b").join("f")).unwrap(),
        SENTINEL,
        "{context}: sentinel was modified"
    );
    let mut names: Vec<_> = std::fs::read_dir(outside.join("b"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, vec![std::ffi::OsString::from("f")], "{context}");
    let top: Vec<_> = std::fs::read_dir(outside)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(top.len(), 1, "{context}: stray entries beside b/");
}

/// An ancestor (`a`) is swapped between a real directory and a symlink to an
/// outside tree while deep operations run through `a/b/...`. Whatever the
/// interleaving, nothing lands outside and nothing outside is read.
#[test]
fn ancestor_swapped_for_symlink_mid_walk_never_escapes() {
    both_walk_modes(|mode| {
        let tmp = TempDir::new("fastwalk-swap");
        let base = tmp.path().to_path_buf();
        let outside = outside_with_sentinel(&base);
        let root_path = base.join("root");
        std::fs::create_dir_all(root_path.join("a").join("b")).unwrap();
        std::fs::write(root_path.join("a").join("b").join("f"), INSIDE).unwrap();

        let rooted = StdRootedDir::open(&root_path).unwrap();
        let a = root_path.join("a");
        let parked = root_path.join("a.parked");
        let stop = AtomicBool::new(false);
        let ops = std::sync::atomic::AtomicU64::new(0);

        std::thread::scope(|scope| {
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _guard = Stop(&stop);
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    // real dir -> parked, symlink to outside in its place,
                    // then restore: every ancestor state an attacker can make.
                    if std::fs::rename(&a, &parked).is_ok() {
                        let _ = std::os::unix::fs::symlink(&outside, &a);
                        std::thread::yield_now();
                        let _ = std::fs::remove_file(&a);
                        let _ = std::fs::rename(&parked, &a);
                    }
                }
            });
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                let _ = rooted.durable_write("a/b/new", INSIDE, PublishOptions::ATOMIC_ONLY);
                if let Ok(Some(bytes)) = rooted.read_file_bounded("a/b/f", ByteBudget::RECORD) {
                    assert_eq!(bytes, INSIDE, "{mode}: read foreign bytes");
                }
                let _ = rooted.chmod("a/b/f", 0o640);
                let _ = rooted.metadata("a/b/f");
                ops.fetch_add(1, Ordering::Relaxed);
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert!(ops.load(Ordering::Relaxed) > 50, "{mode}: harness too thin");
        assert_outside_untouched(&outside, mode);
    });
}

/// Both walks classify the same hostile shapes identically: the typed error
/// code for a symlinked component, a file-as-directory, and plain absence.
#[test]
fn both_walks_classify_hostile_shapes_identically() {
    let mut seen: Vec<Vec<String>> = Vec::new();
    both_walk_modes(|_mode| {
        let tmp = TempDir::new("fastwalk-classify");
        let base = tmp.path().to_path_buf();
        let outside = outside_with_sentinel(&base);
        let root_path = base.join("root");
        std::fs::create_dir_all(root_path.join("x").join("y")).unwrap();
        std::fs::write(root_path.join("x").join("file"), INSIDE).unwrap();
        std::os::unix::fs::symlink(&outside, root_path.join("ln")).unwrap();
        std::os::unix::fs::symlink(root_path.join("x"), root_path.join("inner")).unwrap();
        let rooted = StdRootedDir::open(&root_path).unwrap();

        let mut row = Vec::new();
        for rel in [
            "x/y/z",            // absent leaf
            "missing/deeper/f", // absent ancestors
            "x/file/g",         // file used as a directory
            "ln/b/f",           // symlink to outside as ancestor
            "inner/y/z",        // symlink to INSIDE as ancestor: still refused
            "x/y/../../x/y/z",  // dot-dot is invalid before any syscall
        ] {
            let outcome = match rooted.metadata(rel) {
                Ok(None) => "absent".to_string(),
                Ok(Some(meta)) => format!("present:{:?}", meta.kind),
                Err(e) => format!("error:{}", e.code),
            };
            row.push(format!("{rel} => {outcome}"));
        }
        // Creation through the same walks.
        for rel in ["x/y/new/leaf", "ln/b/new", "x/file/under"] {
            let outcome = match rooted.durable_write(rel, INSIDE, PublishOptions::ATOMIC_ONLY) {
                Ok(_) => "written".to_string(),
                Err(e) => format!("error:{}", e.code),
            };
            row.push(format!("write {rel} => {outcome}"));
        }
        assert_outside_untouched(&outside, "classification");
        seen.push(row);
    });
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], seen[1], "walk modes disagree");
    // And the shapes really are refused, not silently accepted.
    let joined = seen[0].join("\n");
    assert!(joined.contains("ln/b/f => error:"), "{joined}");
    assert!(joined.contains("inner/y/z => error:"), "{joined}");
    assert!(joined.contains("x/file/g => error:"), "{joined}");
    assert!(joined.contains("missing/deeper/f => absent"), "{joined}");
}

/// Nothing is remembered between operations: renaming an ancestor away is
/// visible to the very next call, a fresh chain is created under the name,
/// and an ancestor replaced by a symlink is refused.
#[test]
fn renamed_or_replaced_ancestor_is_seen_by_the_next_operation() {
    both_walk_modes(|mode| {
        let tmp = TempDir::new("fastwalk-rename");
        let base = tmp.path().to_path_buf();
        let outside = outside_with_sentinel(&base);
        let root_path = base.join("root");
        std::fs::create_dir_all(&root_path).unwrap();
        let rooted = StdRootedDir::open(&root_path).unwrap();

        rooted
            .durable_write("a/b/f1", INSIDE, PublishOptions::ATOMIC_ONLY)
            .unwrap();
        assert!(rooted.metadata("a/b/f1").unwrap().is_some(), "{mode}");

        // Ancestor renamed away.
        std::fs::rename(root_path.join("a"), root_path.join("a-moved")).unwrap();
        assert!(
            rooted.metadata("a/b/f1").unwrap().is_none(),
            "{mode}: stale view of a renamed ancestor"
        );
        rooted
            .durable_write("a/b/f2", INSIDE, PublishOptions::ATOMIC_ONLY)
            .unwrap();
        assert!(root_path.join("a/b/f2").exists(), "{mode}");
        assert!(
            !root_path.join("a-moved/b/f2").exists(),
            "{mode}: write followed the moved directory"
        );
        assert!(root_path.join("a-moved/b/f1").exists());

        // Ancestor replaced by a symlink to the outside tree.
        std::fs::rename(root_path.join("a"), root_path.join("a-real")).unwrap();
        std::os::unix::fs::symlink(&outside, root_path.join("a")).unwrap();
        let err = rooted
            .durable_write("a/b/f3", INSIDE, PublishOptions::ATOMIC_ONLY)
            .expect_err("a symlinked ancestor must refuse");
        assert_eq!(err.code, "fs/type-mismatch", "{mode}: {err}");
        assert!(rooted.chmod("a/b/f", 0o600).is_err(), "{mode}");
        assert_outside_untouched(&outside, mode);
    });
}

/// A forbidden identity is still enforced on deep paths: the fast walk steps
/// aside whenever the set is non-empty, so every intermediate is witnessed.
#[test]
fn forbidden_identity_is_still_enforced_on_deep_paths() {
    both_walk_modes(|mode| {
        let tmp = TempDir::new("fastwalk-forbidden");
        let root_path = tmp.path().join("root");
        std::fs::create_dir_all(root_path.join("a").join("b")).unwrap();
        std::fs::write(root_path.join("a").join("b").join("f"), INSIDE).unwrap();
        let forbidden = StdRootedDir::open(&root_path.join("a").join("b"))
            .unwrap()
            .identity();
        let mut rooted = StdRootedDir::open(&root_path).unwrap();
        assert!(rooted.metadata("a/b/f").unwrap().is_some());
        rooted.forbid_identity(forbidden);
        let err = rooted
            .durable_write("a/b/g", INSIDE, PublishOptions::ATOMIC_ONLY)
            .expect_err("forbidden directory must refuse");
        assert_eq!(err.code, "fs/forbidden-identity", "{mode}: {err}");
        assert!(!root_path.join("a/b/g").exists(), "{mode}");
    });
}

/// The backend primitive itself: no-follow on EVERY component, kernel errors
/// preserved.
#[test]
fn open_path_refuses_symlinks_in_any_component() {
    both_walk_modes(|mode| {
        let tmp = TempDir::new("fastwalk-open-path");
        let base = tmp.path();
        let outside = outside_with_sentinel(base);
        let root_path = base.join("root");
        std::fs::create_dir_all(root_path.join("p").join("q")).unwrap();
        std::fs::write(root_path.join("p").join("file"), INSIDE).unwrap();
        std::os::unix::fs::symlink(&outside, root_path.join("p").join("ln")).unwrap();
        let root = StdDir::open_root(&root_path).unwrap();

        assert!(root.open_path(&["p", "q"]).is_ok(), "{mode}");
        assert!(root.open_path(&[]).is_ok(), "{mode}");
        // A symlink ancestor is refused by the kernel (ELOOP from openat2) or by
        // O_NOFOLLOW|O_DIRECTORY (ENOTDIR from the loop); never followed, never Ok.
        let linked = root.open_path(&["p", "ln", "b"]).err().unwrap();
        assert!(
            matches!(linked.raw_os_error(), Some(40 | 20)),
            "{mode}: symlink ancestor must refuse, got {linked:?}"
        );
        let linked_last = root.open_path(&["p", "ln"]).err().unwrap();
        assert!(
            matches!(linked_last.raw_os_error(), Some(40 | 20)),
            "{mode}"
        );
        let notdir = root.open_path(&["p", "file", "x"]).err().unwrap();
        assert_eq!(notdir.raw_os_error(), Some(20), "{mode}: ENOTDIR expected");
        let absent = root.open_path(&["p", "nope", "x"]).err().unwrap();
        assert_eq!(absent.kind(), std::io::ErrorKind::NotFound, "{mode}");
    });
}
