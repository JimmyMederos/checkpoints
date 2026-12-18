//! Paths compared as the filesystem compares them (docs/HAZARDS.md W31).
//!
//! Three comparisons read a path through `std::fs::canonicalize` and
//! compared the answer, byte for byte, with a path the registry recorded. On
//! Windows the answer is verbatim (`\\?\C:\...`), long-named and in the case
//! found on disk, so it never equalled the recorded path:
//!
//! - A: the store inside the tree went unseen (reclaim would delete it);
//! - B: every git tree read as a subdirectory of its own repository;
//! - C: every restore to a tree's recorded path read as "the parent moved".
//!
//! Each place is reached through the system temp directory, as a command
//! run from a shell would be: on the CI runner and on the test box its path
//! holds an 8.3 alias (`RUNNER~1`), which `canonicalize` expands.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::reclaim::vcs::{probe, Storage, VcsReclaim};
use crate::registry::canonical_tree;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-real-path-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// The spellings of `path` a person could type: as given, and on Windows
/// in upper and lower case too.
fn spellings(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if cfg!(windows) {
        let text = path.to_string_lossy();
        out.push(PathBuf::from(text.to_uppercase()));
        out.push(PathBuf::from(text.to_lowercase()));
    }
    out
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A.
#[test]
fn a_store_inside_the_tree_is_seen_however_its_path_is_spelled() {
    let scratch = Scratch::new("store");
    let typed = scratch.0.join("ws");
    std::fs::create_dir_all(typed.join(".checkpoints")).unwrap();
    let tree = canonical_tree(&typed).unwrap();
    for spelled in spellings(&typed.join(".checkpoints")) {
        assert!(
            crate::reclaim::store_inside(&crate::reclaim::real_store(&spelled), &tree),
            "{} inside {}",
            spelled.display(),
            tree.display()
        );
    }
    std::fs::create_dir_all(scratch.0.join("elsewhere/.checkpoints")).unwrap();
    let elsewhere = crate::reclaim::real_store(&scratch.0.join("elsewhere/.checkpoints"));
    assert!(!crate::reclaim::store_inside(&elsewhere, &tree));
}

/// B: a standalone clone and a linked worktree, each at its recorded path.
#[test]
fn a_git_tree_is_its_own_top_level_and_its_storage_is_placed_right() {
    let scratch = Scratch::new("git");
    let repo = scratch.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let root = canonical_tree(&repo).unwrap();
    match probe(&root) {
        VcsReclaim::Git(facts) => {
            assert_eq!(facts.storage, Storage::InsideTree, "{facts:?}");
            assert!(!facts.linked, "{facts:?}");
        }
        other => panic!("{} read as {other:?}", root.display()),
    }
    git(&repo, &["worktree", "add", "-q", "--detach", "../linked"]);
    let linked = canonical_tree(&scratch.0.join("linked")).unwrap();
    match probe(&linked) {
        VcsReclaim::Git(facts) => {
            assert_eq!(facts.storage, Storage::Outside, "{facts:?}");
            assert!(facts.linked, "{facts:?}");
        }
        other => panic!("{} read as {other:?}", linked.display()),
    }
}

/// C: the real path of a recorded path is the recorded path itself, even
/// when it is reached through an alias or in another case.
#[test]
fn a_recorded_path_leads_to_itself() {
    let scratch = Scratch::new("restore");
    let typed = scratch.0.join("parent");
    std::fs::create_dir_all(&typed).unwrap();
    let recorded = canonical_tree(&typed).unwrap().join("ws");
    assert_eq!(crate::restore::real_path(&recorded), recorded);
    for spelled in spellings(&typed.join("ws")) {
        let real = crate::restore::real_path(&spelled);
        assert!(
            checkpoint_fs::ntfs::same_path(&real, &recorded),
            "{} leads to {}, recorded {}",
            spelled.display(),
            real.display(),
            recorded.display()
        );
    }
}

/// D: a path the registry holds is claimed however a later command spells
/// it, and so is a path inside a tree being reclaimed. On Windows,
/// `ws new w2 --path C:\work\foo` once went through while `w1` held
/// `C:\work\Foo` (its tree gone), leaving two records on one tree.
#[test]
fn a_registered_path_is_claimed_however_it_is_spelled() {
    use crate::registry::{AdoptRequest, Registry, STATE_CREATING, STATE_RECLAIMING};

    let scratch = Scratch::new("claimed");
    let store = scratch.0.join("project/.checkpoints");
    std::fs::create_dir_all(&store).unwrap();
    let tree = scratch.0.join("Foo");
    std::fs::create_dir_all(tree.join("inner")).unwrap();
    let registry = Registry::open(&store);
    let adopt = |tree: &Path| {
        registry.adopt(AdoptRequest {
            tree,
            name: None,
            project_id: Some("demo"),
        })
    };
    let held = adopt(&tree).unwrap().record;
    for spelled in spellings(Path::new(&held.path)) {
        let mut other = held.clone();
        other.workspace_id = "ws-00000000000000aa".into();
        other.name = "other".into();
        other.state = STATE_CREATING.into();
        other.path = spelled.to_str().unwrap().into();
        let err = registry.begin_create(&other).unwrap_err();
        assert_eq!(err.code, "ws/new-path-claimed", "{}", err.message);

        let mut reclaiming = held.clone();
        reclaiming.state = STATE_RECLAIMING.into();
        registry.write_locked(&reclaiming).unwrap();
        other.path = spelled.join("inner").to_str().unwrap().into();
        let err = registry.begin_create(&other).unwrap_err();
        assert_eq!(err.code, "ws/new-path-claimed", "{}", err.message);
        // The same refusal when the reclaiming record is the one spelled
        // otherwise, for adopt as for `ws new`.
        reclaiming.path = spelled.to_str().unwrap().into();
        registry.write_locked(&reclaiming).unwrap();
        let err = adopt(&tree.join("inner")).unwrap_err();
        assert_eq!(err.code, "ws/reclaiming", "{}", err.message);
        registry.write_locked(&held).unwrap();
    }
    assert_eq!(
        registry.list().unwrap().records.len(),
        1,
        "nothing was written"
    );
}

/// E: the default slot picker skips a slot a record holds, however the
/// record and the project are spelled. A record at `...\proj.ws\SLOT-01`
/// (its tree gone) once left `slot-01` free, and `ws new` then failed at
/// its claim check.
#[test]
fn a_held_slot_is_skipped_however_it_is_spelled() {
    use crate::registry::{AdoptRequest, Registry};

    let scratch = Scratch::new("slot");
    let project = scratch.0.join("Proj");
    let slot = scratch.0.join("Proj.ws").join("slot-01");
    let store = scratch.0.join("project/.checkpoints");
    for dir in [&project, &slot, &store] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let registry = Registry::open(&store);
    let held = registry
        .adopt(AdoptRequest {
            tree: &slot,
            name: None,
            project_id: Some("demo"),
        })
        .unwrap()
        .record;
    std::fs::remove_dir_all(&slot).unwrap();
    let no_repository = scratch.0.join("no-repository");
    for spelled in spellings(Path::new(&held.path)) {
        let mut record = held.clone();
        record.path = spelled.to_str().unwrap().into();
        registry.write_locked(&record).unwrap();
        let listing = registry.list().unwrap();
        for project in spellings(&project) {
            let target = crate::create::default_target(&project, &no_repository, &listing).unwrap();
            assert!(
                target.ends_with("slot-02"),
                "record at {}, project {}: {}",
                spelled.display(),
                project.display(),
                target.display()
            );
        }
    }
}

/// F: a place compared for git's registrations (`same_place`) is one
/// place however it is spelled, there or not; on Windows that includes
/// the verbatim spelling and any letter case, whatever the repository says.
#[test]
fn a_place_is_one_place_however_it_is_spelled() {
    use crate::restore::git::same_place;

    let scratch = Scratch::new("place");
    std::fs::create_dir_all(scratch.0.join("dir")).unwrap();
    for leaf in [&["dir"][..], &["dir", "gone"]] {
        let plain = leaf.iter().fold(scratch.0.clone(), |p, n| p.join(n));
        let mut all = spellings(&plain);
        if cfg!(windows) {
            all.push(PathBuf::from(format!(r"\\?\{}", plain.display())));
        }
        for spelled in all {
            assert!(
                same_place(&plain, &spelled, false),
                "{} and {}",
                plain.display(),
                spelled.display()
            );
        }
    }
    assert!(!same_place(
        &scratch.0.join("dir"),
        &scratch.0.join("dir2"),
        false
    ));
}
