//! B5 at the places that meet a staging container again, with real access
//! lists changed by the system's own tool (`icacls`).

use std::path::PathBuf;

use super::*;
use crate::register::admin::{self, HeadSpec};
use crate::register::engine::{self, Journal, Seams, Spec, Verb};
use crate::register::evidence::SENTINEL;
use crate::registry::{RegisterInfo, PHASE_REGISTERING};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let path = std::env::temp_dir().join(format!(
            "ckpt-ws-staging-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::process::Command::new("attrib")
            .args(["-R", "/S", "/D"])
            .arg(self.0.join("*"))
            .output();
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn icacls(path: &Path, args: &[&str]) {
    let out = std::process::Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "icacls {args:?}: {out:?}");
}

fn set_readonly(path: &Path) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// The record of a run that registered its tree and is about to place it.
struct Recorded(String);

impl Journal for Recorded {
    fn phase(&self) -> String {
        self.0.clone()
    }
    fn register(&self) -> RegisterInfo {
        unreachable!("a placement does not read the registration")
    }
    fn record(
        &mut self,
        phase: &str,
        _register: Option<RegisterInfo>,
    ) -> Result<(), CheckpointError> {
        self.0 = phase.to_string();
        Ok(())
    }
}

const SEAMS: Seams = Seams {
    branching: None,
    branch_made: None,
    registering: "ws-new:registering-recorded",
    published: "ws-new:published",
    sentinel: "ws-new:sentinel-written",
    placing: "ws-new:placing-recorded",
    renamed: "ws-new:renamed-unrecorded",
    placed: "ws-new:placed-recorded",
};

fn place(staging: &Path, target: &Path, journal: &mut Recorded) -> Result<(), CheckpointError> {
    let spec = Spec {
        verb: Verb::New,
        common: staging,
        target,
        staging,
        commit: "",
        head: HeadSpec::Detached(String::new()),
        new_branch: None,
        seams: &SEAMS,
    };
    engine::place(&spec, journal)
}

/// B5 at placement (`ws new`, `ws restore`): a container whose access list
/// changed after the tree was built in it is refused, before its sentinel
/// is written and again before the rename (a run taken up after a crash),
/// and the tree in it is not placed. It used to be placed. Unchanged, it is.
#[test]
fn a_container_whose_access_list_changed_is_not_placed_from() {
    for sentinel_there in [false, true] {
        let scratch = Scratch::new("place");
        let target = scratch.0.join("w1");
        let staging = scratch.0.join(".ckpt-wsnew-1");
        let parent = PlatformRootedDir::open(&scratch.0).unwrap();
        let container = parent.create_private_child_root(".ckpt-wsnew-1").unwrap();
        drop(container.create_fresh_workspace_tree("tree").unwrap());
        drop(container);
        std::fs::write(staging.join("tree").join("a.txt"), b"a").unwrap();
        if sentinel_there {
            std::fs::write(staging.join(SENTINEL), b"placing\n").unwrap();
        }
        icacls(&staging, &["/grant", "*S-1-1-0:(OI)(CI)(M)"]);

        let mut journal = Recorded(PHASE_REGISTERING.to_string());
        let refused = place(&staging, &target, &mut journal);
        assert!(!target.exists(), "placed from a changed container");
        let refused = refused.unwrap_err();
        assert_eq!(
            refused.code, "fs/private-dir-changed",
            "{}",
            refused.message
        );
        let full = staging.display().to_string();
        assert!(refused.message.contains(&full), "{}", refused.message);
        assert_eq!(
            std::fs::read(staging.join("tree").join("a.txt")).unwrap(),
            b"a"
        );
        assert_eq!(staging.join(SENTINEL).exists(), sentinel_there);

        // As ckpt made it again, it is placed, and the container goes.
        icacls(&staging, &["/remove:g", "*S-1-1-0"]);
        let mut journal = Recorded(PHASE_REGISTERING.to_string());
        place(&staging, &target, &mut journal)
            .unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
        assert_eq!(std::fs::read(target.join("a.txt")).unwrap(), b"a");
        assert!(!staging.exists());
    }
}

/// B6a for the emptied container and for the private administrative
/// directory: a read-only one goes too (its contents did already), where
/// the plain removal stopped with access denied at the very last step.
#[test]
fn a_read_only_emptied_container_goes() {
    let scratch = Scratch::new("readonly");
    let parent = PlatformRootedDir::open(&scratch.0).unwrap();
    std::fs::create_dir(scratch.0.join("empty")).unwrap();
    set_readonly(&scratch.0.join("empty"));
    remove_emptied(&parent, "empty").unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert!(!scratch.0.join("empty").exists());

    let common = scratch.0.join("common");
    let private = common.join("ckpt-staging").join("1");
    std::fs::create_dir_all(&private).unwrap();
    std::fs::write(private.join("HEAD"), b"x").unwrap();
    set_readonly(&private);
    admin::remove_private(&common, &private).unwrap();
    assert!(!private.exists());

    // One that holds something stays, whatever its attributes.
    std::fs::create_dir(scratch.0.join("full")).unwrap();
    std::fs::write(scratch.0.join("full").join("f"), b"f").unwrap();
    assert!(remove_emptied(&parent, "full").is_err());
    assert!(scratch.0.join("full").join("f").exists());
}

/// The rename that places a tree replaces nothing, so what appears after the
/// last look at the target is kept too: an empty folder, a file, and either in
/// other letter case.
#[test]
fn the_rename_into_place_replaces_nothing() {
    for (name, folder) in [("tree", true), ("TREE", true), ("tree", false)] {
        let scratch = Scratch::new("noreplace");
        let parent = PlatformRootedDir::open(&scratch.0).unwrap();
        let there = scratch.0.join(name);
        match folder {
            true => std::fs::create_dir(&there).unwrap(),
            false => std::fs::write(&there, b"mine").unwrap(),
        }
        std::fs::create_dir_all(scratch.0.join("box").join("tree")).unwrap();
        std::fs::write(scratch.0.join("box").join("tree").join("a"), b"a").unwrap();
        let container = parent.open_child_root("box").unwrap();
        assert!(container
            .rename_noreplace_into("tree", &parent, "tree")
            .is_err());
        assert!(scratch.0.join("box").join("tree").join("a").exists());
        match folder {
            true => assert_eq!(std::fs::read_dir(&there).unwrap().count(), 0),
            false => assert_eq!(std::fs::read(&there).unwrap(), b"mine"),
        }
    }
}
