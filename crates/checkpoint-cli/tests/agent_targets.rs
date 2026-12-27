//! Real Cargo environment variables, isolated registrations, no live targets.
#![cfg(target_os = "linux")]

#[path = "agent_targets/allocation.rs"]
mod allocation;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::{parse_json_bytes, JsonValue as Value};
use checkpoint_testdir::TestDir;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use ws_sandbox::{get, git, int, text, BIN};

const TARGET: &str = "CARGO_TARGET_DIR";
const BUILD: &str = "CARGO_BUILD_TARGET_DIR";

struct World {
    base: TestDir,
    main: PathBuf,
    parent: PathBuf,
    target: PathBuf,
}

fn project(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["commit", "--allow-empty", "-qm", "base"]);
}

impl World {
    fn new() -> Self {
        let base = TestDir::new("agent-targets");
        let main = base.join("main");
        let parent = base.join("external");
        let target = parent.join("job one");
        fs::create_dir_all(&target).unwrap();
        project(&main);
        let w = Self {
            base,
            main,
            parent,
            target,
        };
        check(w.cmd("projects").args(["add", "."]), 0);
        check(w.cmd("builds").args(["add", "."]).arg(&w.parent), 0);
        w
    }
    fn cmd(&self, verb: &str) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.main)
            .env("HOME", &*self.base)
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env("XDG_CACHE_HOME", self.base.join("cache home"))
            .env_remove("CKPT_AGENT_SESSION")
            .env_remove("CKPT_SUDO_SCAN")
            .env_remove(TARGET)
            .env_remove(BUILD)
            .args([verb, "--json"]);
        cmd
    }
    fn start(&self) -> Command {
        let mut cmd = self.cmd("agent");
        cmd.args(["start", "--task", "compile"]);
        cmd
    }
    fn finish(&self, start: &Value) {
        check(
            self.cmd("agent")
                .args(["finish", text(start, &["session", "session_id"])]),
            0,
        );
    }
    fn claims(&self) -> Vec<Value> {
        let doc = check(self.cmd("builds").arg("list"), 0);
        get(&doc, &["claims"]).as_array().unwrap().to_vec()
    }
    fn no_reservations(&self) {
        assert!(self.claims().is_empty());
        let doc = check(self.cmd("agent").arg("list"), 0);
        assert!(get(&doc, &["sessions"]).as_array().unwrap().is_empty());
    }
}

fn check(cmd: &mut Command, expected: i32) -> Value {
    let out = cmd.output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(expected),
        "{cmd:?}: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_json_bytes(&out.stdout).unwrap()
}

#[test]
fn automatic_claim_uses_invoking_subdirectory_and_competing_agents_cannot_share_it() {
    let w = World::new();
    let tree = w.base.join("linked");
    git(
        &w.main,
        &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
    );
    let src = tree.join("src");
    fs::create_dir(&src).unwrap();
    let start = check(
        w.start()
            .current_dir(&src)
            .env(TARGET, "../../external/job one")
            .env(BUILD, &w.target),
        0,
    );
    assert_eq!(text(&start, &["target_source"]), TARGET);
    assert_eq!(text(&start, &["env", TARGET]), w.target.to_str().unwrap());
    assert_eq!(
        text(&start, &["session", "checkout"]),
        tree.to_str().unwrap()
    );
    let claims = w.claims();
    assert_eq!(claims.len(), 1);
    let claim = text(&claims[0], &["claim_id"]);
    assert_eq!(claim, text(&start, &["session", "claim_id"]));
    assert!(get(&claims[0], &["released_at"]).is_null());

    let failed = check(
        w.cmd("agent")
            .env(BUILD, &w.target)
            .args(["run", "--", "touch", "conflicting"]),
        1,
    );
    assert_eq!(text(&failed, &["code"]), "builds/claimed");
    assert!(!w.main.join("conflicting").exists());
    assert_eq!(claims, w.claims());
    w.finish(&start);
    assert!(!get(&w.claims()[0], &["released_at"]).is_null());
}

#[test]
fn runner_resolves_fallback_at_the_child_cwd_and_supplies_an_absolute_target() {
    let w = World::new();
    let src = w.main.join("src");
    fs::create_dir(&src).unwrap();
    let verify = r#"
        test "$PWD" = "$1" &&
        test "$CARGO_TARGET_DIR" = "$2" &&
        test -z "${CARGO_BUILD_TARGET_DIR+x}" &&
        test -n "$CKPT_AGENT_SESSION"
    "#;
    let run = check(
        w.cmd("agent")
            .env(BUILD, "../../external/job one")
            .arg("run")
            .arg(&src)
            .args(["--", "sh", "-c", verify, "job"])
            .arg(&src)
            .arg(&w.target),
        0,
    );
    assert_eq!(text(&run, &["target_source"]), BUILD);
    assert_eq!(int(&run, &["exit_code"]), 0);
    assert_eq!(
        text(&run, &["session", "target"]),
        w.target.to_str().unwrap()
    );
    assert_eq!(text(&run, &["session", "state"]), "finished");
    assert!(!get(&w.claims()[0], &["released_at"]).is_null());
}

#[test]
fn no_target_or_unapproved_paths_leave_cargo_untouched() {
    let w = World::new();
    let start = check(w.start().env(TARGET, ""), 0);
    assert_eq!(text(&start, &["target_source"]), "none");
    assert!(get(&start, &["session", "target"]).is_null());
    w.finish(&start);
    let verify = r#"
        test "$CARGO_TARGET_DIR" = '../external-other/missing' &&
        test "$CARGO_BUILD_TARGET_DIR" = local
    "#;
    let run = check(
        w.cmd("agent")
            .env(TARGET, "../external-other/missing")
            .env(BUILD, "local")
            .args(["run", "--", "sh", "-c", verify]),
        0,
    );
    assert_eq!(text(&run, &["target_source"]), "unregistered");
    assert!(get(&run, &["session", "target"]).is_null());
    assert!(!w.base.join("external-other").exists() && !w.main.join("local").exists());
    assert!(w.claims().is_empty());
}

#[test]
fn ambiguous_variables_need_an_explicit_choice() {
    let w = World::new();
    let other = w.parent.join("other");
    fs::create_dir(&other).unwrap();
    for (target, build) in [
        (&w.target, &other),
        (&w.target, &w.main),
        (&w.main, &w.target),
    ] {
        let doc = check(w.start().env(TARGET, target).env(BUILD, build), 1);
        assert_eq!(text(&doc, &["code"]), "builds/target-conflict");
    }
    w.no_reservations();
    let doc = check(
        w.start()
            .env(TARGET, &other)
            .env(BUILD, &w.main)
            .arg("--target")
            .arg(&w.target),
        0,
    );
    assert_eq!(text(&doc, &["target_source"]), "explicit");
    assert_eq!(text(&doc, &["env", TARGET]), w.target.to_str().unwrap());
    w.finish(&doc);
}

#[test]
fn malformed_approved_paths_and_aliases_are_never_silently_inherited() {
    let w = World::new();
    let nested = w.target.join("debug");
    fs::create_dir(&nested).unwrap();
    symlink(&w.parent, w.base.join("alias")).unwrap();
    symlink(&w.main, w.parent.join("escape")).unwrap();
    symlink(&w.target, w.parent.join("alias")).unwrap();
    fs::write(w.parent.join("file"), "keep").unwrap();
    for path in [
        "../external",
        "../external/file",
        "../external/escape",
        "../external/alias/../job one",
        "../external/job one/debug",
        "../external/missing",
        "../alias/job one",
        "../alias/missing",
        "../external/missing/../job one",
    ] {
        let doc = check(w.start().env(TARGET, path), 1);
        assert_eq!(text(&doc, &["code"]), "builds/path", "{path}");
    }
    assert!(!w.parent.join("missing").exists());
    w.no_reservations();
}

#[test]
fn another_projects_registered_parent_is_not_a_fallback() {
    let w = World::new();
    let other = w.base.join("second");
    project(&other);
    check(w.cmd("projects").arg("add").arg(&other), 0);
    let doc = check(w.start().current_dir(other).env(TARGET, &w.target), 1);
    assert_eq!(text(&doc, &["code"]), "builds/checkout");
    w.no_reservations();
}

#[test]
fn a_noop_agent_cannot_turn_old_unowned_output_into_a_handoff() {
    let w = World::new();
    let marker = w.target.join(".rustc_info.json");
    fs::write(&marker, "{}").unwrap();
    for source in [TARGET, BUILD] {
        let start = check(w.start().env(source, &w.target), 0);
        w.finish(&start);
        let claim = &w.claims()[0];
        assert_eq!(text(claim, &["target_source"]), source);
        assert_eq!(get(claim, &["review_only"]), &true.into());
        let refusal = check(
            w.cmd("builds")
                .arg("plan")
                .arg(&w.target)
                .args(["--idle", "0s"]),
            1,
        );
        assert_eq!(text(&refusal, &["code"]), "builds/needs-owner");
    }
    assert_eq!(fs::read(marker).unwrap(), b"{}");
}

#[test]
fn replacing_the_target_does_not_transfer_a_handoff() {
    let w = World::new();
    let start = check(w.start().env(TARGET, &w.target), 0);
    assert_eq!(get(&w.claims()[0], &["review_only"]), &false.into());
    fs::write(w.target.join(".rustc_info.json"), "{}").unwrap();
    w.finish(&start);
    fs::rename(&w.target, w.base.join("original")).unwrap();
    fs::create_dir(&w.target).unwrap();
    fs::write(w.target.join(".rustc_info.json"), "{}").unwrap();
    let start = check(w.start().env(TARGET, &w.target), 0);
    assert_eq!(get(&w.claims()[0], &["review_only"]), &true.into());
    w.finish(&start);
}

#[test]
fn only_empty_released_targets_can_switch_checkouts() {
    let w = World::new();
    let other = w.base.join("linked");
    git(
        &w.main,
        &["worktree", "add", "-q", "--detach", other.to_str().unwrap()],
    );
    let start = check(w.start().env(TARGET, &w.target), 0);
    fs::write(w.target.join("old-binary"), "previous build").unwrap();
    w.finish(&start);
    let claims = w.claims();
    let sessions = check(w.cmd("agent").arg("list"), 0);
    let refused = |cmd: &mut Command| {
        let doc = check(cmd.current_dir(&other), 1);
        assert_eq!(text(&doc, &["code"]), "builds/checkout-mismatch");
        assert!(!other.join("launched").exists());
        assert_eq!(w.claims(), claims);
        assert_eq!(check(w.cmd("agent").arg("list"), 0), sessions);
    };
    for key in [TARGET, BUILD] {
        refused(
            w.cmd("agent")
                .env(key, &w.target)
                .args(["run", "--", "touch", "launched"]),
        );
    }
    refused(w.start().arg("--target").arg(&w.target));
    refused(
        w.cmd("builds")
            .args(["claim", "."])
            .arg(&w.target)
            .arg("job"),
    );
    let renamed = w.parent.join("renamed");
    fs::rename(&w.target, &renamed).unwrap();
    refused(
        w.cmd("builds")
            .args(["run", "."])
            .arg(&renamed)
            .args(["job", "--", "touch", "launched"]),
    );
    fs::rename(&renamed, &w.target).unwrap();
    fs::remove_file(w.target.join("old-binary")).unwrap();
    let start = check(w.start().current_dir(&other).env(TARGET, &w.target), 0);
    assert_eq!(get(&w.claims()[0], &["review_only"]), &false.into());
    w.finish(&start);
}

#[test]
fn a_new_automatic_claim_checks_for_writes_since_the_previous_release() {
    let w = World::new();
    let start = check(w.start().env(TARGET, &w.target), 0);
    let marker = w.target.join(".rustc_info.json");
    fs::write(&marker, "{}").unwrap();
    w.finish(&start);
    let start = check(w.start().env(TARGET, &w.target), 0);
    assert_eq!(get(&w.claims()[0], &["review_only"]), &false.into());
    w.finish(&start);

    // The filesystem timestamp may have lower resolution than SystemTime.
    // Set a visibly later mtime so this assertion does not depend on sleeps.
    let file = fs::File::options().write(true).open(&marker).unwrap();
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2))
        .unwrap();
    drop(file);
    let start = check(w.start().env(TARGET, &w.target), 0);
    assert_eq!(get(&w.claims()[0], &["review_only"]), &true.into());
    w.finish(&start);
}
