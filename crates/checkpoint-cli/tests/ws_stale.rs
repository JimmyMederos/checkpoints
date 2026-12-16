//! `ckpt ws release` and `ckpt ws reclaim --stale --dry-run` (docs/HAZARDS.md,
//! "Agent-box reclaim"): the report says which workspaces a stale reclaim
//! would take and why every other one is left alone, and writes nothing.
//! Linux and Windows; what needs `sudo`, `/proc` or the holder-scan helper is
//! Linux only, and what only Windows does is in `ws_stale_windows.rs`.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[cfg(windows)]
#[path = "../../checkpoint-fs/tests/support/holder.rs"]
mod holder;

/// The child's side of [`holder`]: nothing in a normal run.
#[cfg(windows)]
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

#[cfg(unix)]
use std::process::Child;
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;

use checkpoint_format::JsonValue;
use ws_sandbox::{get, git, git_available, int, json, snapshot, text, Out, Sandbox};

fn sudo_ok() -> bool {
    // Windows needs no sudo, and takes the flag.
    if cfg!(windows) {
        return true;
    }
    Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "linux")]
fn find_visudo() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("CKPT_TEST_VISUDO") {
        let path = std::path::PathBuf::from(path);
        assert!(
            path.is_file(),
            "CKPT_TEST_VISUDO points to missing binary: {}",
            path.display()
        );
        return Some(path);
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = dir.join("visudo");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for fallback in ["/usr/sbin/visudo", "/sbin/visudo"] {
        let candidate = std::path::PathBuf::from(fallback);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn extract_sudoers_rule(stdout: &str, uid: u32) -> String {
    let header = format!("# Account UID: {uid}");
    let mut lines = stdout.lines();
    let rule = lines
        .find(|line| *line == header)
        .and_then(|_| lines.next())
        .unwrap_or_else(|| panic!("missing sudoers rule block in stdout:\n{stdout}"));
    format!("{header}\n{rule}\n")
}

#[cfg(target_os = "linux")]
#[test]
fn holder_scan_setup_prints_installation_and_reports_the_noninteractive_check() {
    let Some(uid) = checkpoint_fs::account::effective_uid().filter(|uid| *uid != 0) else {
        return;
    };
    let out = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(std::env::temp_dir())
        .env_remove("CKPT_HOLDER_SCAN")
        .args(["ws", "setup-holder-scan"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("cargo build --release -p checkpoint-holder-scan"));
    assert!(stdout.contains("sudo install -o root -g root -m 0755 target/release/ckpt-holder-scan /usr/local/libexec/ckpt-holder-scan"));
    let account = Command::new("/usr/bin/id").arg("-un").output().unwrap();
    assert!(account.status.success());
    let account = String::from_utf8(account.stdout).unwrap();
    let account = account.trim_end_matches('\n');
    let emitted = extract_sudoers_rule(&stdout, uid);
    // An account name outside the literal-safe subset (a domain account,
    // non-ASCII, too long) is written as `#<uid>` instead.
    let expected = |who: &str| {
        format!(
            "# Account UID: {uid}\n{who} ALL=(root) NOPASSWD: /usr/local/libexec/ckpt-holder-scan\n"
        )
    };
    assert!(
        emitted == expected(account) || emitted == expected(&format!("#{uid}")),
        "{stdout}"
    );
    match out.status.code() {
        Some(0) => assert!(stdout.contains("without a password")),
        Some(3) => assert!(stdout.contains("Setup check failed")),
        other => panic!(
            "unexpected status {other:?}: {stdout} {}",
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn holder_scan_setup_emitted_sudoers_rule_passes_visudo() {
    let Some(uid) = checkpoint_fs::account::effective_uid().filter(|uid| *uid != 0) else {
        return;
    };
    let Some(visudo) = find_visudo() else {
        eprintln!("SKIPPED: visudo is not available");
        return;
    };
    let out = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(std::env::temp_dir())
        .env_remove("CKPT_HOLDER_SCAN")
        .args(["ws", "setup-holder-scan"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let rule = extract_sudoers_rule(&stdout, uid);
    let sb = Sandbox::bare("holder-setup-visudo");
    let rule_path = sb.0.join("ckpt-holder-scan.sudoers");
    std::fs::write(&rule_path, &rule).unwrap();
    // `-s` (strict) makes classic visudo reject an undefined alias.
    let check = Command::new(&visudo)
        .args(["-c", "-s", "-f"])
        .arg(&rule_path)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "visudo ({}) rejected emitted rule:\n{rule}\nstdout: {}\nstderr: {}",
        visudo.display(),
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn holder_scan_setup_checks_the_overridden_helper_path() {
    if checkpoint_fs::account::effective_uid() == Some(0) {
        return;
    }
    let sb = Sandbox::bare("holder-setup-override");
    let project = sb.project();
    let helper = project.join("missing").join("ckpt-holder-scan");
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(&project)
        .env("CKPT_HOLDER_SCAN", &helper)
        .args(["ws", "setup-holder-scan"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(3), "{stdout}");
    let failed = stdout
        .lines()
        .find(|line| line.starts_with("Setup check failed"))
        .expect("setup check should fail");
    assert!(failed.contains(&helper.display().to_string()), "{failed}");
    // Each check says how it came out; sudo is never reached.
    assert!(
        stdout.contains(&format!(
            "  helper installed at {}: MISSING\n",
            helper.display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("`sudo -n -l` lists the helper: not checked"),
        "{stdout}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn holder_scan_setup_names_a_helper_root_does_not_own() {
    if checkpoint_fs::account::effective_uid() == Some(0) {
        return;
    }
    let sb = Sandbox::bare("holder-setup-untrusted");
    let project = sb.project();
    let helper = project.join("ckpt-holder-scan");
    std::fs::write(&helper, "#!/bin/sh\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(&project)
        .env("CKPT_HOLDER_SCAN", &helper)
        .args(["ws", "setup-holder-scan"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(3), "{stdout}");
    assert!(
        stdout.contains(&format!("helper installed at {}: ok", helper.display())),
        "{stdout}"
    );
    assert!(
        stdout
            .contains("helper and its directories owned by root, writable by no one else: MISSING"),
        "{stdout}"
    );
    assert!(
        stdout.contains("sudo runs the helper without a password: not checked"),
        "{stdout}"
    );
    // A dangling link is something installed there, and wrong: not "missing".
    let dir = project.join("dangling");
    std::fs::create_dir(&dir).unwrap();
    let link = dir.join("ckpt-holder-scan");
    std::os::unix::fs::symlink(dir.join("nowhere"), &link).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(&project)
        .env("CKPT_HOLDER_SCAN", &link)
        .args(["ws", "setup-holder-scan"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(3), "{stdout}");
    assert!(
        stdout.contains(&format!("helper installed at {}: ok", link.display())),
        "{stdout}"
    );
    assert!(
        stdout.contains("writable by no one else: MISSING"),
        "{stdout}"
    );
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
#[cfg(unix)]
struct Running(Child);

#[cfg(unix)]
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

/// Nothing can be saved into a store whose project never was: the report says
/// so, and `--yes` then has nothing to take.
#[test]
fn nothing_is_a_candidate_before_the_project_is_saved() {
    let sb = Sandbox::bare("stale-no-head");
    let id = sb.adopt(&sb.tree("w1"));
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let w1 = row(&doc, "w1");
    assert_eq!(codes(w1), ["ws/no-project-head"]);
    assert_eq!(verdict(w1), "skip");
    let mut args = vec!["ws", "reclaim", "--stale", "--yes", "--idle", "0s"];
    args.extend(sudo_ok().then_some("--sudo-scan"));
    let out = sb.ckpt(&args);
    assert!(out.stdout.contains("ws/no-project-head"), "{}", out.stdout);
    assert!(out.stdout.contains("Nothing to do."), "{}", out.stdout);
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");

    let out = sb.ckpt(&["save"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    assert_eq!(verdict(row(&doc, "w1")), "candidate");
}

#[test]
fn a_process_in_the_tree_or_holding_a_file_keeps_it_out() {
    let sb = Sandbox::new("stale-held");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let quiet = sb.tree("w2");
    sb.adopt(&quiet);
    #[cfg(unix)]
    let (_cwd, fd, pid) = {
        let cwd = Command::new("sleep")
            .arg("60")
            .current_dir(tree.join("src"))
            .spawn();
        let fd = Command::new("sh")
            .arg("-c")
            .arg("exec 3<\"$0\"; exec sleep 60")
            .arg(quiet.join("docs/notes.md"))
            .current_dir(&sb.0)
            .spawn();
        std::thread::sleep(Duration::from_millis(200));
        let fd = Running(fd.unwrap());
        let pid = fd.0.id();
        (Running(cwd.unwrap()), fd, pid)
    };
    #[cfg(windows)]
    let (_cwd, fd, pid) = {
        use holder::{Hold, Holder, GENERIC_READ};
        let cwd = Holder::new(Hold::Cwd, &tree.join("src"));
        // Shares everything, so nothing but the tree's move would meet it.
        let fd = Holder::new(Hold::Open(GENERIC_READ, 7), &quiet.join("docs/notes.md"));
        let pid = fd.pid;
        (cwd, fd, pid)
    };
    // The plan of a named reclaim sees the first on Windows; the second is seen
    // by a stale one alone.
    let (in_use, cwd, file) = match cfg!(windows) {
        true => ("ws/in-use", "directory", "file"),
        false => ("stale/in-use", "cwd", "fd"),
    };
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let w1 = row(&doc, "w1");
    assert_eq!(verdict(w1), "skip");
    assert!(codes(w1).contains(&in_use.to_string()), "{:?}", codes(w1));
    assert_eq!(
        text(&get(w1, &["holders"]).as_array().unwrap()[0], &["how"]),
        cwd
    );
    let w2 = row(&doc, "w2");
    assert!(
        codes(w2).contains(&"stale/in-use".to_string()),
        "{:?}",
        codes(w2)
    );
    let held = get(w2, &["holders"]).as_array().unwrap();
    let held = held.iter().find(|h| int(h, &["pid"]) == i64::from(pid));
    assert_eq!(text(held.expect("the program is named"), &["how"]), file);
    drop(fd);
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
        if cfg!(windows) {
            // With the store, so that it works from any folder.
            message.contains("ckpt ws reclaim wt1 --store='") && message.contains("' --keep-branch")
        } else {
            message.contains("ckpt ws reclaim wt1 --keep-branch")
        },
        "{message}"
    );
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
    if !sudo_ok() {
        eprintln!("SKIPPED: needs passwordless sudo to leave a root-owned file");
        return;
    }
    let sb = Sandbox::new("stale-foreign");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let file = tree.join("target/debug/root.o");
    #[cfg(unix)]
    let status = Command::new("sudo")
        .args(["-n", "sh", "-c"])
        .arg(format!(
            "echo x > {} && chmod a+r {}",
            file.display(),
            file.display()
        ))
        .status();
    // SYSTEM's. This user is an administrator, who may give a file away.
    #[cfg(windows)]
    let status = {
        std::fs::write(&file, "x").unwrap();
        Command::new("icacls")
            .arg(&file)
            .args(["/setowner", "*S-1-5-18"])
            .stdout(std::process::Stdio::null())
            .status()
    };
    assert!(status.unwrap().success());
    let (_, doc) = stale(&sb, &["--idle", "0s"]);
    let w1 = row(&doc, "w1");
    assert!(
        codes(w1).contains(&"stale/foreign-owned".to_string()),
        "{:?}",
        codes(w1)
    );
    #[cfg(unix)]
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
#[cfg(target_os = "linux")]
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
    assert!(text(unreadable, &["message"]).contains("CKPT_SUDO_SCAN=1"));
    // What to run: this very command with --sudo-scan (after the setup
    // command, when the helper is not installed here).
    let next: Vec<&str> = get(&doc, &["next"])
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        next.last().copied(),
        Some("ckpt ws reclaim --stale --dry-run --json --idle 0s --sudo-scan"),
        "{next:?}"
    );
    assert!(
        next.len() == 1 || next[0] == "ckpt ws setup-holder-scan",
        "{next:?}"
    );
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

#[cfg(target_os = "linux")]
#[test]
fn holder_scan_setup_names_the_overridden_helper_in_the_rule_and_install_steps() {
    let Some(uid) = checkpoint_fs::account::effective_uid().filter(|uid| *uid != 0) else {
        return;
    };
    let helper = "/nonexistent-ckpt-test/libexec/ckpt-holder-scan";
    let out = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(std::env::temp_dir())
        .env("CKPT_HOLDER_SCAN", helper)
        .args(["ws", "setup-holder-scan"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(3), "{stdout}");
    assert!(
        stdout.contains("sudo install -d -o root -g root -m 0755 /nonexistent-ckpt-test/libexec\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("target/release/ckpt-holder-scan {helper}\n")),
        "{stdout}"
    );
    let rule = extract_sudoers_rule(&stdout, uid);
    assert!(
        rule.ends_with(&format!(" ALL=(root) NOPASSWD: {helper}\n")),
        "{rule}"
    );
    assert!(!stdout.contains("/usr/local/libexec"), "{stdout}");
}

#[cfg(target_os = "linux")]
#[test]
fn holder_scan_setup_refuses_a_helper_path_sudoers_cannot_hold_plainly() {
    if checkpoint_fs::account::effective_uid()
        .filter(|uid| *uid != 0)
        .is_none()
    {
        return;
    }
    let out = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(std::env::temp_dir())
        .env("CKPT_HOLDER_SCAN", "/opt/my tools/ckpt-holder-scan")
        .args(["ws", "setup-holder-scan"])
        .output()
        .unwrap();
    // cli/usage
    assert_eq!(out.status.code(), Some(2));
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("CKPT_HOLDER_SCAN"), "{stderr}");
}

/// `CKPT_SUDO_SCAN` is read by `ws reclaim --stale` (issue #104): `1` asks
/// the helper (missing here, so sudo is never run, and the report says so
/// and points at the setup), `0` is off, anything else is refused, and the
/// flag wins over it. A plain `ws reclaim <workspace>` scans no processes
/// and never reads it.
#[cfg(target_os = "linux")]
#[test]
fn ckpt_sudo_scan_is_read_by_stale_reclaim_only() {
    let python = Command::new("python3").args(["-c", "pass"]).status();
    if !python.is_ok_and(|s| s.success()) {
        eprintln!("SKIPPED: python3 is not available to drop dumpability");
        return;
    }
    let sb = Sandbox::new("stale-sudo-scan-env");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let ready = sb.0.join("undumpable.ready");
    let _agent = Running(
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
            .current_dir(&tree)
            .spawn()
            .unwrap(),
    );
    let started = std::time::Instant::now();
    while !ready.exists() {
        assert!(started.elapsed() < Duration::from_secs(10), "never ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    let missing = sb.0.join("no-helper/ckpt-holder-scan");
    let missing = missing.to_str().unwrap();
    let look = [
        "ws",
        "reclaim",
        "--stale",
        "--dry-run",
        "--json",
        "--idle",
        "0s",
    ];
    let next = |doc: &JsonValue| -> Vec<String> {
        get(doc, &["next"])
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    let reasons = |doc: &JsonValue| -> Vec<(String, String)> {
        get(row(doc, "w1"), &["reasons"])
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    text(r, &["code"]).to_string(),
                    text(r, &["message"]).to_string(),
                )
            })
            .collect()
    };

    let on = sb.ckpt_env(
        &[("CKPT_SUDO_SCAN", "1"), ("CKPT_HOLDER_SCAN", missing)],
        &look,
    );
    assert_eq!(on.code, 3, "{}{}", on.stdout, on.stderr);
    let doc = json(&on);
    let why = reasons(&doc);
    assert!(
        why.iter().any(|(c, _)| c == "stale/sudo-scan-failed"),
        "{why:?}"
    );
    let (_, unreadable) = why
        .iter()
        .find(|(c, _)| c == "stale/process-unreadable")
        .expect("unreadable reason");
    assert!(
        unreadable.contains("could not run the helper"),
        "{unreadable}"
    );
    assert!(!unreadable.contains("--sudo-scan ran"), "{unreadable}");
    assert_eq!(next(&doc), ["ckpt ws setup-holder-scan"]);
    assert!(on.stdout.contains("ckpt ws setup-holder-scan"));

    let off = sb.ckpt_env(
        &[("CKPT_SUDO_SCAN", "0"), ("CKPT_HOLDER_SCAN", missing)],
        &look,
    );
    assert_eq!(off.code, 3, "{}{}", off.stdout, off.stderr);
    let doc = json(&off);
    assert!(!reasons(&doc)
        .iter()
        .any(|(c, _)| c == "stale/sudo-scan-failed"));
    assert_eq!(
        next(&doc),
        [
            "ckpt ws setup-holder-scan",
            "ckpt ws reclaim --stale --dry-run --json --idle 0s --sudo-scan"
        ]
    );

    let bad = [("CKPT_SUDO_SCAN", "yes"), ("CKPT_HOLDER_SCAN", missing)];
    let refused = sb.ckpt_env(&bad, &look);
    assert_eq!(refused.code, 2, "{}{}", refused.stdout, refused.stderr);
    assert!(
        refused.stdout.contains("CKPT_SUDO_SCAN"),
        "{}",
        refused.stdout
    );
    let mut flagged = look.to_vec();
    flagged.push("--sudo-scan");
    let flag_wins = sb.ckpt_env(&bad, &flagged);
    assert_eq!(
        flag_wins.code, 3,
        "{}{}",
        flag_wins.stdout, flag_wins.stderr
    );
    let plain = sb.ckpt_env(&bad, &["ws", "reclaim", "w1", "--dry-run", "--json"]);
    assert_ne!(plain.code, 2, "{}{}", plain.stdout, plain.stderr);
    assert!(!plain.stdout.contains("CKPT_SUDO_SCAN"), "{}", plain.stdout);
}
