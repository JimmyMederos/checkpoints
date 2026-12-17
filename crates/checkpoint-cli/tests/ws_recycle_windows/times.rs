//! A build tool takes a source that is not later than its output for
//! unchanged (H154): what is placed is later than all that was carried.

use std::time::{Duration, SystemTime};

use super::*;

fn written(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

fn set_written(path: &Path, at: SystemTime) {
    let file = std::fs::OpenOptions::new().write(true).open(path);
    file.unwrap().set_modified(at).unwrap();
}

/// Output a moment ahead of the clock, as a tool that rounds up writes it. The
/// index has the times that are there.
#[test]
fn placed_files_are_later_than_all_the_build_output() {
    let (w, _, c2) = setup("times-later");
    let tree = w.ws("agent-1");
    let app = tree.join("target/debug/app");
    let ahead = SystemTime::now() + Duration::from_millis(1900);
    set_written(&app, ahead);
    recycled(&w, &c2);
    for placed in ["src/main.rs", "src/deep", "gen/g00.txt", "gen/g29.txt"] {
        assert!(written(&tree.join(placed)) > ahead, "{placed}");
    }
    assert!(
        written(&tree.join("keep/k05.txt")) < ahead,
        "it was not placed"
    );
    assert_eq!(written(&app), ahead);
    assert_exact(&w, &tree, &c2, "times");
}

/// With output from the future no time would be both later and true.
#[test]
fn build_output_from_the_future_is_refused() {
    let (w, _, c2) = setup("times-future");
    let app = w.ws("agent-1").join("target/debug/app");
    set_written(&app, SystemTime::now() + Duration::from_secs(3600));
    let said = refused(&w, &c2, "ws/recycle-future-times");
    assert!(said.contains("target/debug/app"), "{said}");
}

/// Somebody builds in the half-recycled tree before it goes on: what was staged
/// before that build is placed with a later time than its output.
#[test]
fn a_build_in_a_stopped_recycle_is_older_than_what_is_placed_after_it() {
    for seam in ["ws-recycle:cleared-unplaced", "ws-recycle:mid-place"] {
        let (w, _, c2) = setup("times-resumed");
        let tree = w.ws("agent-1");
        kill(&w, seam, &c2);
        std::thread::sleep(Duration::from_millis(50));
        let built = tree.join("target/debug/built-meanwhile");
        std::fs::write(&built, "from half a tree\n").unwrap();
        let at = written(&built);
        let out = ck(&w, &["ws", "new", "agent-2", "--continue"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        for placed in ["src/main.rs", "gen/g29.txt"] {
            assert!(written(&tree.join(placed)) > at, "{seam}: {placed}");
        }
        assert_exact(&w, &tree, &c2, seam);
    }
}

/// The real thing: Cargo, warm, builds what changed and nothing else.
#[test]
fn cargo_builds_what_changed_and_only_that() {
    let (w, _, _) = setup("times-cargo");
    let proj = w.proj();
    write(
        &proj,
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\", \"lib\"]\nresolver = \"2\"\n",
    );
    let package = |name: &str, more: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{more}")
    };
    let needs = "[dependencies]\nlib = { path = \"../lib\" }\n";
    write(&proj, "app/Cargo.toml", &package("app", needs));
    write(
        &proj,
        "app/src/main.rs",
        "fn main() { println!(\"old {}\", lib::n()); }\n",
    );
    write(&proj, "lib/Cargo.toml", &package("lib", ""));
    write(&proj, "lib/src/lib.rs", "pub fn n() -> u32 { 7 }\n");
    let cargo = |dir: &Path, args: &[&str]| {
        let mut command = std::process::Command::new(env!("CARGO"));
        command
            .args(args)
            .arg("--offline")
            .current_dir(dir)
            .env_remove("CARGO_TARGET_DIR");
        let out = command.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (text(&out.stdout), text(&out.stderr))
    };
    cargo(&proj, &["generate-lockfile"]);
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "old"]);
    let old = rev(&w, "HEAD");
    write(
        &proj,
        "app/src/main.rs",
        "fn main() { println!(\"new {}\", lib::n()); }\n",
    );
    w.git(&proj, &["commit", "-q", "-am", "new"]);
    let new = rev(&w, "HEAD");
    let made = ["ws", "new", "cold", "--rev", &old, "--no-sync"];
    assert_eq!(ck(&w, &made).code, 0);
    let tree = w.ws("cold");
    assert_eq!(cargo(&tree, &["run", "-q"]).0.trim(), "old 7");
    assert_eq!(ck(&w, &["ws", "release", "cold"]).code, 0);
    let next = ["ws", "new", "warm", "--recycle-from", "cold", "--rev", &new];
    let out = ck(&w, &next);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(w.ws("warm"), tree);
    let (said, built) = cargo(&tree, &["run"]);
    assert_eq!(said.trim(), "new 7");
    assert!(
        built.contains("Compiling app") && !built.contains("Compiling lib"),
        "{built}"
    );
    // And back, right away.
    assert_eq!(ck(&w, &["ws", "release", "warm"]).code, 0);
    let back = [
        "ws",
        "new",
        "again",
        "--recycle-from",
        "warm",
        "--rev",
        &old,
    ];
    assert_eq!(ck(&w, &back).code, 0);
    let (said, built) = cargo(&tree, &["run"]);
    assert_eq!(said.trim(), "old 7");
    assert!(
        built.contains("Compiling app") && !built.contains("Compiling lib"),
        "{built}"
    );
}
