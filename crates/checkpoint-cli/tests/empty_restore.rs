//! A restore into an empty directory has nothing to rescue, and says so
//! instead of leaving a `pre-restore-*` head holding nothing. The rescue
//! exists for what a restore deletes or overwrites; where the directory holds
//! none of it, the rescue is skipped, and only then.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

struct World {
    base: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-empty-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj/src")).unwrap();
        let world = World {
            base: fs::canonicalize(&base).unwrap(),
        };
        fs::write(world.proj().join("README.md"), "the project\n").unwrap();
        fs::write(world.proj().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        assert_eq!(world.run(&["init", "--project", "demo"]).code, 0);
        let out = world.run(&["save"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        world
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn empty_dir(&self, name: &str) -> PathBuf {
        let dir = self.base.join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run(&self, args: &[&str]) -> Out {
        let output = Command::new(BIN)
            .current_dir(self.proj())
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .output()
            .expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn heads_all(&self) -> String {
        self.run(&["heads", "--all", "--json"]).stdout
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .output();
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

const NOTHING: &str = "the directory was empty, so there was nothing to rescue";

#[test]
fn h50_restore_files_into_an_empty_directory_makes_no_rescue_head() {
    let w = World::new("restore");
    let target = w.empty_dir("fresh");
    let before = w.heads_all();
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(
        !out.stdout.contains("rescued the pre-restore tree"),
        "{}",
        out.stdout
    );
    assert_eq!(
        fs::read_to_string(target.join("README.md")).unwrap(),
        "the project\n"
    );
    assert_eq!(w.heads_all(), before, "a head was made to hold nothing");

    // The machine document says the same: no rescue, said as null.
    let target = w.empty_dir("fresh-json");
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
        "--json",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("\"rescue_ref\": null"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("\"rescue_head\": null"),
        "{}",
        out.stdout
    );
    assert_eq!(w.heads_all(), before);
}

#[test]
fn h50_a_directory_with_anything_the_restore_replaces_still_gets_its_rescue() {
    let w = World::new("occupied");
    // An existing file that the restore overwrites.
    let target = w.empty_dir("occupied");
    fs::write(target.join("README.md"), "somebody's own words\n").unwrap();
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("rescued the pre-restore tree as checkpoint"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(w.heads_all().contains("pre-restore-"), "{}", w.heads_all());
    // The rescue holds what was overwritten.
    let back = w.empty_dir("brought-back");
    let head = {
        let doc = checkpoint_format::parse_json(&w.heads_all()).unwrap();
        let heads = doc
            .as_object()
            .unwrap()
            .get("heads")
            .and_then(|h| h.as_array())
            .unwrap();
        heads
            .iter()
            .filter_map(|h| h.as_object().unwrap().get("name").and_then(|n| n.as_str()))
            .find(|n| n.starts_with("pre-restore-"))
            .unwrap()
            .to_string()
    };
    let out = w.run(&[
        "restore-files",
        &head,
        "--root",
        s(&back),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join("README.md")).unwrap(),
        "somebody's own words\n"
    );
}

#[test]
fn h50_a_file_the_rescue_cannot_read_is_never_taken_for_an_empty_directory() {
    let w = World::new("unreadable");
    let target = w.empty_dir("locked");
    let locked = target.join("README.md");
    fs::write(&locked, "cannot be read\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let before = w.heads_all();
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    // Either the restore refuses, or it leaves a rescue; it never reports an
    // empty directory it could not see into.
    assert!(
        !out.stdout.contains(NOTHING),
        "{}{}",
        out.stdout,
        out.stderr
    );
    if out.code == 0 {
        assert_ne!(
            w.heads_all(),
            before,
            "a restore over an unreadable file left no rescue"
        );
    }
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o644));
}

#[test]
fn h50_load_and_take_into_an_empty_directory_make_no_rescue_head_either() {
    let w = World::new("load-take");
    let before = w.heads_all();
    let target = w.empty_dir("load-here");
    let out = w.run(&[
        "load",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(
        !out.stdout.contains("rescued the pre-load tree"),
        "{}",
        out.stdout
    );
    assert_eq!(w.heads_all(), before);

    let target = w.empty_dir("take-here");
    let out = w.run(&[
        "take",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
        "--",
        "README.md",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(target.join("README.md").exists());
    assert_eq!(w.heads_all(), before);
}
