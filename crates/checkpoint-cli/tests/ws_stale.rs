//! `ckpt ws release` and `ckpt ws reclaim --stale --dry-run` (docs/HAZARDS.md,
//! "Agent-box reclaim"): the report says which workspaces a stale reclaim
//! would take and why every other one is left alone, and writes nothing.
//! Linux only, like every `ws` command (Windows refuses the family: W12).
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::process::{Child, Command};
use std::time::Duration;

use checkpoint_format::JsonValue;
use ws_sandbox::{get, git, git_available, int, json, snapshot, text, Out, Sandbox};

fn sudo_ok() -> bool {
    Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success())
}

/// The report, as JSON. A machine always has processes of the user that do
/// not allow inspection (`ssh-agent`, `systemd --user`): where passwordless
/// sudo exists the report reads them (`--sudo-scan`) so the verdicts are the
/// tree's own; elsewhere `stale/process-unreadable` is dropped from the
/// reasons [`codes`] returns and [`verdict`] judges without it.
fn stale(sb: &Sandbox, extra: &[&str]) -> (Out, JsonValue) {
    let mut args = vec!["ws", "reclaim", "--stale", "--dry-run", "--json"];
    if sudo_ok() {
        args.push("--sudo-scan");
    }
    args.extend_from_slice(extra);
    let out = sb.ckpt(&args);
    assert!(
        out.code == 0 || out.code == 3,
        "{}{}",
        out.stdout,
        out.stderr
    );
    let doc = json(&out);
    (out, doc)
}

/// The row for workspace `name`.
fn row<'a>(doc: &'a JsonValue, name: &str) -> &'a JsonValue {
    get(doc, &["workspaces"])
        .as_array()
        .unwrap()
        .iter()
        .find(|w| text(w, &["workspace", "name"]) == name)
        .unwrap_or_else(|| panic!("no row for {name}"))
}

fn codes(row: &JsonValue) -> Vec<String> {
    get(row, &["reasons"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| text(r, &["code"]).to_string())
        .filter(|code| code != "stale/process-unreadable")
        .collect()
}

/// The row's verdict, judged without `stale/process-unreadable` (see
/// [`stale`]).
fn verdict(row: &JsonValue) -> String {
    let reasons = get(row, &["reasons"]).as_array().unwrap();
    let rest: Vec<&JsonValue> = reasons
        .iter()
        .filter(|r| text(r, &["code"]) != "stale/process-unreadable")
        .collect();
    if rest.is_empty() {
        "candidate".to_string()
    } else if rest
        .iter()
        .any(|r| get(r, &["cannot_tell"]).as_bool().unwrap())
    {
        "cannot_tell".to_string()
    } else {
        "skip".to_string()
    }
}

/// A process kept alive for the test, killed on drop.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_fresh_tree_is_too_recent_and_an_idle_one_is_a_candidate_with_its_sizes() {
    let sb = Sandbox::new("stale-idle");
    let tree = sb.tree("w1");
    sb.adopt(&tree);

    let (_, doc) = stale(&sb, &[]);
    let w1 = row(&doc, "w1");
    assert_eq!(verdict(w1), "skip");
    assert_eq!(codes(w1), ["stale/recent-change"]);
    assert_eq!(int(&doc, &["idle_seconds"]), 86_400);

    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let w1 = row(&doc, "w1");
    assert_eq!(verdict(w1), "candidate");
    assert!(codes(w1).is_empty());
    assert_eq!(text(w1, &["plan_verdict"]), "ok");
    // target/ is what .ckptignore designates disposable.
    assert_eq!(int(w1, &["frees", "bytes"]), 250_000);
    assert_eq!(int(w1, &["frees", "files"]), 2);
    assert!(int(w1, &["saves", "files"]) >= 3);
    assert_eq!(int(&doc, &["totals", "candidates"]), 1);
    assert_eq!(int(&doc, &["totals", "frees_bytes"]), 250_000);
}

#[test]
fn a_process_in_the_tree_or_holding_a_file_keeps_it_out() {
    let sb = Sandbox::new("stale-held");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let quiet = sb.tree("w2");
    sb.adopt(&quiet);
    let _cwd = Running(
        Command::new("sleep")
            .arg("60")
            .current_dir(tree.join("src"))
            .spawn()
            .unwrap(),
    );
    let fd = Running(
        Command::new("sh")
            .arg("-c")
            .arg("exec 3<\"$0\"; exec sleep 60")
            .arg(quiet.join("docs/notes.md"))
            .current_dir(&sb.0)
            .spawn()
            .unwrap(),
    );
    std::thread::sleep(Duration::from_millis(200));
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let w1 = row(&doc, "w1");
    assert_eq!(verdict(w1), "skip");
    assert!(
        codes(w1).contains(&"stale/in-use".to_string()),
        "{:?}",
        codes(w1)
    );
    assert_eq!(
        text(&get(w1, &["holders"]).as_array().unwrap()[0], &["how"]),
        "cwd"
    );
    let w2 = row(&doc, "w2");
    assert!(
        codes(w2).contains(&"stale/in-use".to_string()),
        "{:?}",
        codes(w2)
    );
    let held = &get(w2, &["holders"]).as_array().unwrap()[0];
    assert_eq!(text(held, &["how"]), "fd");
    assert_eq!(int(held, &["pid"]), i64::from(fd.0.id()));
    assert_eq!(int(&doc, &["totals", "candidates"]), 0);
}

#[test]
fn released_only_takes_only_released_workspaces_and_undo_takes_the_release_back() {
    let sb = Sandbox::new("stale-released");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);

    let (_, doc) = stale(&sb, &["--idle", "0s", "--released-only"]);
    assert_eq!(codes(row(&doc, "w1")), ["stale/not-released"]);

    let out = sb.ckpt(&["ws", "release", "w1", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(text(&json(&out), &["action"]), "released");
    let at = text(&json(&out), &["workspace", "released_at"]).to_string();
    assert_eq!(text(&sb.record(&id), &["released_at"]), at);
    let (_, doc) = stale(&sb, &["--idle", "0s", "--released-only"]);
    assert_eq!(verdict(row(&doc, "w1")), "candidate");

    let out = sb.ckpt(&["ws", "release", "w1", "--undo", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(text(&json(&out), &["action"]), "unreleased");
    let record = sb.record(&id);
    assert!(record.as_object().unwrap().get("released_at").is_none());
    let (_, doc) = stale(&sb, &["--idle", "0s", "--released-only"]);
    assert_eq!(codes(row(&doc, "w1")), ["stale/not-released"]);
}

#[test]
fn unpushed_commits_are_reported_by_the_reclaim_plan() {
    if !git_available() {
        eprintln!("SKIPPED: git is not available");
        return;
    }
    let sb = Sandbox::new("stale-unpushed");
    let origin = ws_sandbox::repo(&sb, "r1");
    let bare = ws_sandbox::with_origin(&sb, &origin, "r1");
    let clone = sb.ws_dir().join("c1");
    git(&sb.ws_dir(), &["clone", "-q", bare.to_str().unwrap(), "c1"]);
    ws_sandbox::write(&clone, "src/new.rs", "fn new() {}\n");
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "local only"]);
    sb.adopt(&clone);
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let c1 = row(&doc, "c1");
    assert_ne!(verdict(c1), "candidate");
    // A standalone clone's own code for commits no remote holds.
    assert!(
        codes(c1).contains(&"ws/clone-unpushed-commits".to_string()),
        "{:?}",
        codes(c1)
    );
}

/// A stale reclaim never keeps a branch: `--keep-branch` with `--stale` is
/// refused, not ignored, and a linked worktree with unpushed commits says
/// to push, naming `--keep-branch` only for the reclaim by hand.
#[test]
fn keep_branch_is_refused_with_stale_and_the_row_does_not_offer_it() {
    if !git_available() {
        eprintln!("SKIPPED: git is not available");
        return;
    }
    let sb = Sandbox::new("stale-keep-branch");
    for extra in [&["--dry-run"][..], &["--yes"][..]] {
        let mut args = vec!["ws", "reclaim", "--stale", "--keep-branch"];
        args.extend_from_slice(extra);
        let out = sb.ckpt(&args);
        assert_eq!(out.code, 2, "{extra:?}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains("cli/usage"), "{}", out.stderr);
        assert!(out.stderr.contains("--keep-branch"), "{}", out.stderr);
    }
    let main = ws_sandbox::repo(&sb, "r1");
    ws_sandbox::with_origin(&sb, &main, "r1");
    let wt = sb.ws_dir().join("wt1");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );
    ws_sandbox::write(&wt, "src/new.rs", "fn new() {}\n");
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "local only"]);
    sb.adopt(&wt);
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let reasons = get(row(&doc, "wt1"), &["reasons"]).as_array().unwrap();
    let unpushed = reasons
        .iter()
        .find(|r| text(r, &["code"]) == "ws/unpushed-commits")
        .unwrap_or_else(|| panic!("{reasons:?}"));
    let message = text(unpushed, &["message"]);
    assert!(
        !message.contains("pass --keep-branch"),
        "a stale run does not take the flag: {message}"
    );
    assert!(
        message.contains("ckpt ws reclaim wt1 --keep-branch"),
        "{message}"
    );
}

/// A `sudo` that never answers is stopped after its deadline: the scan is
/// cannot-tell (`stale/sudo-scan-failed`), and the run ends instead of
/// holding the stale-run lock for good.
#[test]
fn a_sudo_that_never_answers_is_stopped_and_the_scan_is_cannot_tell() {
    let sb = Sandbox::new("stale-sudo-hang");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    // Only processes ckpt cannot read send it to sudo; a machine without
    // any has nothing to test here.
    let plain = sb.ckpt(&["ws", "reclaim", "--stale", "--dry-run", "--json"]);
    let unreadable = get(row(&json(&plain), "w1"), &["reasons"])
        .as_array()
        .unwrap()
        .iter()
        .any(|r| text(r, &["code"]) == "stale/process-unreadable");
    if !unreadable {
        eprintln!("SKIPPED: no process of this user forbids inspection, so sudo is never asked");
        return;
    }
    let bin = ws_sandbox::hanging(&sb, "sudo");
    let env = [("CKPT_SUBPROCESS_TIMEOUT_SECS", "1")];
    for mode in ["--dry-run", "--yes"] {
        let out = ws_sandbox::ckpt_bounded(
            &sb,
            &bin,
            &env,
            &[
                "ws",
                "reclaim",
                "--stale",
                mode,
                "--sudo-scan",
                "--idle",
                "0s",
                "--json",
            ],
            Duration::from_secs(30),
        );
        assert_eq!(out.code, 3, "{mode}: {}{}", out.stdout, out.stderr);
        let w1 = row(&json(&out), "w1").clone();
        assert!(
            codes(&w1).contains(&"stale/sudo-scan-failed".to_string()),
            "{mode}: {w1:?}"
        );
        assert_eq!(verdict(&w1), "cannot_tell", "{mode}");
        assert!(
            tree.join("src/lib.rs").exists(),
            "{mode}: nothing was taken"
        );
    }
}

/// H123: the stale reclaim judges with the ordinary plan, so an untracked
/// file under an ignored path keeps the tree out of it too.
#[test]
fn an_untracked_file_under_an_ignored_path_keeps_the_tree_out() {
    if !git_available() {
        eprintln!("SKIPPED: git is not available");
        return;
    }
    let sb = Sandbox::new("stale-untracked-ignored");
    let origin = ws_sandbox::repo(&sb, "r1");
    let bare = ws_sandbox::with_origin(&sb, &origin, "r1");
    let clone = sb.ws_dir().join("c1");
    git(&sb.ws_dir(), &["clone", "-q", bare.to_str().unwrap(), "c1"]);
    ws_sandbox::write(&clone, ".ckptignore", "target/\nbuild/\n");
    ws_sandbox::write(&clone, "src/build/new_work.rs", "fn new_work() {}\n");
    sb.adopt(&clone);
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let c1 = row(&doc, "c1");
    assert_ne!(verdict(c1), "candidate");
    assert!(
        codes(c1).contains(&"ws/untracked-ignored".to_string()),
        "{:?}",
        codes(c1)
    );
}

#[test]
fn files_owned_by_another_account_keep_the_tree_out() {
    let sudo = Command::new("sudo").args(["-n", "true"]).status();
    if !sudo.is_ok_and(|s| s.success()) {
        eprintln!("SKIPPED: needs passwordless sudo to leave a root-owned file");
        return;
    }
    let sb = Sandbox::new("stale-foreign");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let file = tree.join("target/debug/root.o");
    let status = Command::new("sudo")
        .args(["-n", "sh", "-c"])
        .arg(format!(
            "echo x > {} && chmod a+r {}",
            file.display(),
            file.display()
        ))
        .status()
        .unwrap();
    assert!(status.success());
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let w1 = row(&doc, "w1");
    assert!(
        codes(w1).contains(&"stale/foreign-owned".to_string()),
        "{:?}",
        codes(w1)
    );
    let _ = Command::new("sudo")
        .args(["-n", "rm", "-f"])
        .arg(&file)
        .status();
}

#[test]
fn the_report_writes_nothing_and_a_run_without_yes_refuses() {
    let sb = Sandbox::new("stale-nothing");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let before_tree = snapshot(&tree);
    let before_store = snapshot(&sb.store());

    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    assert_eq!(verdict(row(&doc, "w1")), "candidate");
    let mut args = vec!["ws", "reclaim", "--stale", "--dry-run", "--idle", "0s"];
    if sudo_ok() {
        args.push("--sudo-scan");
    }
    let human = sb.ckpt(&args);
    assert!(human.code == 0 || human.code == 3, "{}", human.stderr);
    if sudo_ok() {
        assert!(human.stdout.contains("TAKE  w1"), "{}", human.stdout);
    }
    assert!(
        human.stdout.contains("Nothing was changed."),
        "{}",
        human.stdout
    );

    let real = sb.ckpt(&["ws", "reclaim", "--stale", "--idle", "0s", "--json"]);
    assert_eq!(real.code, 1, "{}{}", real.stdout, real.stderr);
    assert!(
        real.stdout.contains("ws/reclaim-needs-yes")
            || real.stderr.contains("ws/reclaim-needs-yes")
    );

    assert_eq!(snapshot(&tree), before_tree);
    assert_eq!(snapshot(&sb.store()), before_store);
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

#[test]
fn stale_takes_no_name_and_idle_needs_a_unit() {
    let sb = Sandbox::new("stale-usage");
    let out = sb.ckpt(&["ws", "reclaim", "w1", "--stale", "--dry-run"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    let out = sb.ckpt(&["ws", "reclaim", "--stale", "--dry-run", "--idle", "24"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    let out = sb.ckpt(&["ws", "release"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
}

/// The Codex case: an agent that marks itself not dumpable while it works in
/// its tree. Without privilege it cannot be inspected, so the tree is
/// "cannot tell", never a candidate; `--sudo-scan` sees it in the tree.
#[test]
fn an_uninspectable_process_working_in_the_tree_is_cannot_tell_and_sudo_scan_finds_it() {
    let python = Command::new("python3").args(["-c", "pass"]).status();
    if !python.is_ok_and(|s| s.success()) {
        eprintln!("SKIPPED: python3 is not available to drop dumpability");
        return;
    }
    let sb = Sandbox::new("stale-undumpable");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let ready = sb.0.join("undumpable.ready");
    let agent = Running(
        Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(concat!(
                "import ctypes,sys,time\n",
                "assert ctypes.CDLL(None).prctl(4,0,0,0,0)==0\n", // PR_SET_DUMPABLE 0
                "open(sys.argv[1],'w').close()\n",
                "time.sleep(60)\n",
            ))
            .arg(&ready)
            .current_dir(tree.join("src"))
            .spawn()
            .unwrap(),
    );
    let started = std::time::Instant::now();
    while !ready.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the agent never became ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = sb.ckpt(&[
        "ws",
        "reclaim",
        "--stale",
        "--dry-run",
        "--json",
        "--idle",
        "0s",
    ]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    let w1 = row(&doc, "w1");
    assert_eq!(text(w1, &["verdict"]), "cannot_tell");
    let unreadable = get(w1, &["reasons"])
        .as_array()
        .unwrap()
        .iter()
        .find(|r| text(r, &["code"]) == "stale/process-unreadable")
        .expect("unreadable reason");
    assert!(text(unreadable, &["message"]).contains("--sudo-scan"));
    let listed = get(w1, &["uninspectable"])
        .as_array()
        .unwrap()
        .iter()
        .find(|p| int(p, &["pid"]) == i64::from(agent.0.id()))
        .expect("the agent is listed as uninspectable");
    assert_eq!(text(listed, &["command"]), "python3");
    if !sudo_ok() {
        eprintln!("SKIPPED (second half): needs passwordless sudo for --sudo-scan");
        return;
    }
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let w1 = row(&doc, "w1");
    assert_eq!(verdict(w1), "skip");
    assert!(
        codes(w1).contains(&"stale/in-use".to_string()),
        "{:?}",
        codes(w1)
    );
    let held = get(w1, &["holders"])
        .as_array()
        .unwrap()
        .iter()
        .find(|h| int(h, &["pid"]) == i64::from(agent.0.id()))
        .expect("the agent is a holder");
    assert_eq!(text(held, &["how"]), "cwd");
    assert!(!get(w1, &["reasons"])
        .as_array()
        .unwrap()
        .iter()
        .any(|r| text(r, &["code"]) == "stale/process-unreadable"));
}
