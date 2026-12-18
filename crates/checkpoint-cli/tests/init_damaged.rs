//! `ckpt init` never writes a new config over a store that has lost its
//! store.json. The config holds the KDF salt that sealed ENV values are keyed
//! to: a fresh one would make them unreadable for good.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct World {
    base: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        let base = std::env::temp_dir().join(format!("ckpt-initdmg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj")).unwrap();
        World {
            base: fs::canonicalize(&base).unwrap(),
        }
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn store(&self) -> PathBuf {
        self.proj().join(".checkpoints")
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let output = Command::new(BIN)
            .current_dir(self.proj())
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .output()
            .unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

fn assert_refused_as_damaged(w: &World, what: &str) {
    let (code, stdout, stderr) = w.run(&["init", "--project", "OTHER"]);
    assert_eq!(code, 3, "{what}: {stdout}{stderr}");
    assert!(
        stderr.starts_with("REFUSED [store/config-unreadable]"),
        "{what}: {stderr}"
    );
    assert!(stderr.contains("store.json"), "{what}: {stderr}");
    assert!(stderr.contains("backup"), "{what}: {stderr}");
    assert!(!stdout.contains("initialized"), "{what}: {stdout}");
}

#[test]
fn init_over_a_store_that_lost_its_config_refuses_and_writes_nothing() {
    let w = World::new("lost");
    fs::write(w.proj().join("a.txt"), "a\n").unwrap();
    assert_eq!(w.run(&["init", "--project", "p"]).0, 0);
    assert_eq!(w.run(&["save"]).0, 0);
    fs::remove_file(w.store().join("store.json")).unwrap();
    assert_refused_as_damaged(&w, "a saved store without store.json");
    assert!(
        !w.store().join("store.json").exists(),
        "init wrote a new config"
    );
    // Nothing else changed either: the head is where it was.
    assert!(w.store().join("heads/main.json").exists());
}

#[test]
fn any_sign_of_an_existing_store_refuses_and_only_an_unfinished_init_does_not() {
    let existing: &[&str] = &[
        "records/ab/abcdef.json",
        "heads/main.json",
        "objects/ab/cdef",
        "objects/pack-1.pack",
        "journal/0001.json",
        "workspaces/ws-1.json",
        "current-head.json",
        "gc/receipts/x",
        "restore/restore-intent.json",
        "quarantine/x",
        "weird.txt",
    ];
    for (index, entry) in existing.iter().enumerate() {
        let w = World::new(&format!("sign{index}"));
        for dir in ["objects", "records", "heads", "tmp"] {
            fs::create_dir_all(w.store().join(dir)).unwrap();
        }
        let path = w.store().join(entry);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "x").unwrap();
        assert_refused_as_damaged(&w, entry);
        assert!(
            !w.store().join("store.json").exists(),
            "{entry}: init wrote a config"
        );
    }
    // A symlink anywhere is not something an init leaves.
    let w = World::new("symlink");
    fs::create_dir_all(w.store().join("heads")).unwrap();
    std::os::unix::fs::symlink("/nonexistent", w.store().join("heads/link")).unwrap();
    assert_refused_as_damaged(&w, "a symlink in heads");

    // What a half-finished init of its own leaves is not an existing store:
    // the four empty directories, and scratch files in tmp.
    let w = World::new("unfinished");
    for dir in ["objects", "records", "heads", "tmp"] {
        fs::create_dir_all(w.store().join(dir)).unwrap();
    }
    fs::write(w.store().join("tmp/store.json.staging"), "{").unwrap();
    let (code, stdout, stderr) = w.run(&["init", "--project", "p"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(w.store().join("store.json").exists());
}

#[test]
fn a_store_json_that_is_not_an_object_is_config_unreadable_from_init_too() {
    for text in ["[1,2]", "\"text\"", "7", "null", "true"] {
        let w = World::new("nonobject");
        fs::create_dir_all(w.store()).unwrap();
        fs::write(w.store().join("store.json"), text).unwrap();
        let (code, stdout, stderr) = w.run(&["init", "--project", "p"]);
        assert_eq!(code, 3, "{text}: {stdout}{stderr}");
        assert!(
            stderr.starts_with("REFUSED [store/config-unreadable]"),
            "{text}: {stderr}"
        );
        assert!(stderr.contains("store.json"), "{text}: {stderr}");
        assert!(!stderr.contains("schema"), "{text}: {stderr}");
        assert_eq!(
            fs::read_to_string(w.store().join("store.json")).unwrap(),
            text
        );
    }
}

#[allow(dead_code)]
fn _unused(_: &Path) {}
