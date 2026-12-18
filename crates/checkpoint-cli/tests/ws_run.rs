//! `ckpt ws run`: a workspace's command in a systemd user scope, released
//! when systemd no longer has the scope (docs/HAZARDS.md, Agent sessions),
//! and the stale reclaim's `approve` verdict (Timer policy).
//!
//! Needs a user systemd (`systemd-run --user`); the stale-report checks also
//! need passwordless sudo for `--sudo-scan`. Without them a test says
//! SKIPPED loudly and passes.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "ws_run/reclaim.rs"]
mod reclaim;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::process::Command;
use std::time::{Duration, Instant};

use checkpoint_format::JsonValue;
use ws_sandbox::{get, json, text, Out, Sandbox};

fn user_systemd(test: &str) -> bool {
    let ok = Command::new("systemctl")
        .args(["--user", "show", "--property=Version", "--value"])
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty());
    if !ok {
        eprintln!("SKIPPED {test}: needs a user systemd");
    }
    ok
}

fn sudo_ok(test: &str) -> bool {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

fn report(sb: &Sandbox, extra: &[&str]) -> JsonValue {
    let mut args = vec![
        "ws",
        "reclaim",
        "--stale",
        "--sudo-scan",
        "--idle",
        "0s",
        "--json",
    ];
    args.extend_from_slice(extra);
    let out = sb.ckpt(&args);
    assert!(
        out.code == 0 || out.code == 3,
        "{}{}",
        out.stdout,
        out.stderr
    );
    json(&out)
}

fn row<'a>(doc: &'a JsonValue, name: &str) -> &'a JsonValue {
    get(doc, &["workspaces"])
        .as_array()
        .unwrap()
        .iter()
        .find(|w| text(w, &["workspace", "name"]) == name)
        .unwrap()
}

fn codes(row: &JsonValue) -> Vec<String> {
    get(row, &["reasons"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| text(r, &["code"]).to_string())
        .collect()
}

fn session_of(sb: &Sandbox, id: &str) -> Option<String> {
    sb.record(id)
        .as_object()
        .unwrap()
        .get("session")
        .map(|s| text(s, &["unit"]).to_string())
}

fn released(sb: &Sandbox, id: &str) -> bool {
    sb.record(id)
        .as_object()
        .unwrap()
        .get("released_at")
        .is_some()
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn the_command_runs_in_the_tree_returns_its_exit_code_and_its_end_releases_the_workspace() {
    if !user_systemd("run-releases") {
        return;
    }
    let sb = Sandbox::new("ws-run");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let out = sb.ckpt(&[
        "ws",
        "run",
        "w1",
        "--",
        "sh",
        "-c",
        "pwd > where.txt; exit 7",
    ]);
    assert_eq!(out.code, 7, "{}{}", out.stdout, out.stderr);
    let wrote = std::fs::read_to_string(tree.join("where.txt")).unwrap();
    assert_eq!(wrote.trim(), tree.canonicalize().unwrap().to_str().unwrap());
    assert!(out.stderr.contains("released"), "{}", out.stderr);
    assert_eq!(session_of(&sb, &id), None);
    assert!(released(&sb, &id));
}

/// systemd-run (254 and later) expands `$NAME`, `${NAME}` and `$$` in every
/// argument of a scope's command. The command's arguments reach it as
/// typed, and a store whose path holds a `$` still gets its start marker.
#[test]
fn dollar_signs_reach_the_command_as_typed() {
    if !user_systemd("run-dollars") {
        return;
    }
    let sb = Sandbox::new("ws-run-$HOME-$$-${USER}");
    assert!(sb.0.to_str().unwrap().contains("$HOME"));
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let typed = "$HOME ${USER} $$ $1";
    let out = sb.ckpt(&[
        "ws",
        "run",
        "w1",
        "--",
        "sh",
        "-c",
        "printf '%s' \"$1\" > said.txt",
        "sh",
        typed,
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!out.stderr.contains("did not start"), "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(tree.join("said.txt")).unwrap(),
        typed
    );
    assert_eq!(session_of(&sb, &id), None);
    assert!(released(&sb, &id), "its end is a release");
}

#[test]
fn shell_positional_parameters_match_a_direct_invocation() {
    if !user_systemd("run-shell-argv") {
        return;
    }
    let sb = Sandbox::new("ws-run-shell-argv");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let script = "printf '%s|' \"$0\" \"$@\"";
    for args in [&["-c", script, "x", "y", "z"][..], &["-c", script][..]] {
        let direct = Command::new("sh")
            .current_dir(&tree)
            .args(args)
            .output()
            .unwrap();
        assert!(direct.status.success(), "{:?}", direct.stderr);
        let mut through_ckpt = vec!["ws", "run", "w1", "--", "sh"];
        through_ckpt.extend_from_slice(args);
        let out = sb.ckpt(&through_ckpt);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(out.stdout.as_bytes(), direct.stdout, "{args:?}");
    }
}

#[test]
fn a_command_name_ending_in_a_newline_and_its_arguments_are_verbatim() {
    if !user_systemd("run-verbatim") {
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    let sb = Sandbox::new("ws-run-verbatim");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let name = "-with 'quotes'\n";
    ws_sandbox::write(&tree, name, "#!/bin/sh\nprintf '%s\\0' \"$@\"\n");
    std::fs::set_permissions(tree.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = sb.ckpt(&[
        "ws",
        "run",
        "w1",
        "--",
        &format!("./{name}"),
        "two words",
        "'\"\n",
        "-x",
        "",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout, "two words\0'\"\n\0-x\0\0");
}

#[test]
fn a_leading_dash_command_runs_once_without_running_other_path_entries() {
    if !user_systemd("run-leading-dash") {
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    let sb = Sandbox::new("ws-run-leading-dash");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let bin = sb.project().join("bin");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    for (name, script) in [
        ("-demo", "printf 'demo:%s|' \"$@\""),
        ("--", "printf '%s\\n' 'unexpected --' >> probe-ran"),
        ("-a", "printf '%s\\n' 'unexpected -a' >> probe-ran"),
    ] {
        ws_sandbox::write(&bin, name, &format!("#!/bin/sh\n{script}\n"));
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let locate = |name: &str| {
        let out = Command::new("/bin/sh")
            .args(["-c", "command -v \"$1\"", "sh", name])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim_end().to_owned())
    };
    let launcher = locate("systemd-run").unwrap();
    for shell in [Some("/bin/sh".to_owned()), locate("dash")]
        .into_iter()
        .flatten()
    {
        if shell != "/bin/sh" {
            fake_systemd_run(
                &bin,
                r#"
for arg do
    shift
    if [ "$arg" = /bin/sh ]; then arg=$CKPT_TEST_SHELL; fi
    set -- "$@" "$arg"
done
exec "$CKPT_TEST_SYSTEMD_RUN" "$@"
"#,
            );
        }
        let out = Command::new(ws_sandbox::BIN)
            .current_dir(sb.project())
            .args(["ws", "run", "w1", "--", "-demo", "two words", "-x"])
            .env("PATH", &path)
            .env("CKPT_TEST_SHELL", &shell)
            .env("CKPT_TEST_SYSTEMD_RUN", &launcher)
            .output()
            .unwrap();
        assert!(out.status.success(), "{shell}: {:?}", out.stderr);
        assert!(
            !tree.join("probe-ran").exists(),
            "{shell} ran a probe command"
        );
        assert_eq!(out.stdout, b"demo:two words|demo:-x|", "{shell}");
    }
}

#[test]
fn a_launcher_that_returns_success_without_running_the_command_is_refused() {
    if !user_systemd("run-false-success") {
        return;
    }
    let sb = Sandbox::new("ws-run-false-success");
    let id = sb.adopt(&sb.tree("w1"));
    let bin = sb.project().join("bin");
    fake_systemd_run(&bin, "exit 0");
    let out = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "run", "w1", "--", "true"])
        .env("PATH", format!("bin:{}", std::env::var("PATH").unwrap()))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("ws/run-failed"), "{stderr}");
    assert!(session_of(&sb, &id).is_none());
    assert!(!released(&sb, &id));
}

#[test]
fn a_scope_created_after_ckpt_was_killed_does_not_run_the_command() {
    if !user_systemd("run-killed-during-launch") {
        return;
    }
    let sb = Sandbox::new("ws-run-killed-during-launch");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let bin = sb.0.join("bin");
    let quote = |name| ws_sandbox::sh_quote(sb.0.join(name).to_str().unwrap());
    let path = std::env::var("PATH").unwrap();
    fake_systemd_run(
        &bin,
        &format!(
            r#"
PATH={launcher_path}; export PATH
if [ "$1" = --help ]; then exec systemd-run "$@"; fi
: > {ready}
for i in $(seq 300); do
  if [ -e {go} ]; then
    systemd-run "$@" 2> {log}
    printf '%s\n' "$?" > {done}
    exit
  fi
  sleep 0.1
done
"#,
            launcher_path = ws_sandbox::sh_quote(&path),
            ready = quote("ready"),
            go = quote("go"),
            done = quote("done"),
            log = quote("log"),
        ),
    );
    let mut first = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "run", "w1", "--", "sh", "-c", "touch too-late"])
        .env("PATH", format!("{}:{path}", bin.display()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the launcher to pause before creating its scope", || {
        sb.0.join("ready").is_file()
    });
    let old_scope = session_of(&sb, &id).unwrap();
    first.kill().unwrap();
    first.wait().unwrap();
    let second = sb.ckpt(&["ws", "run", "w1", "--", "true"]);
    std::fs::write(sb.0.join("go"), "").unwrap();
    wait_until("the original launcher to finish", || {
        sb.0.join("done").is_file()
    });
    assert_eq!(second.code, 0, "{}{}", second.stdout, second.stderr);
    assert!(
        released(&sb, &id),
        "{old_scope} was replaced by the second run"
    );
    assert!(
        !tree.join("too-late").exists(),
        "{old_scope} ran after release"
    );
    let log = std::fs::read_to_string(sb.0.join("log")).unwrap();
    assert!(
        log.contains("the ckpt runner ended before the command could start"),
        "{log}"
    );
}

fn fake_systemd_run(bin: &std::path::Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(bin).unwrap();
    let launcher = bin.join("systemd-run");
    std::fs::write(&launcher, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_child_left_running_keeps_the_session_until_it_ends_whatever_the_agent_did() {
    if !user_systemd("run-child") || !sudo_ok("run-child") {
        return;
    }
    let sb = Sandbox::new("ws-run-child");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let stop = sb.0.join("stop");
    let script = format!(
        // Its own output: an inherited pipe would hold the harness's read open.
        "(while [ ! -e {} ]; do sleep 0.1; done) </dev/null >/dev/null 2>&1 & kill -KILL $$",
        ws_sandbox::sh_quote(stop.to_str().unwrap())
    );
    let out = sb.ckpt(&["ws", "run", "w1", "--", "sh", "-c", &script]);
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("still in"), "{}", out.stderr);
    let unit = session_of(&sb, &id).expect("the session goes on");
    assert!(!released(&sb, &id));

    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert!(codes(row(&doc, "w1")).contains(&"stale/in-session".to_string()));
    // One session at a time.
    let second = sb.ckpt(&["ws", "run", "w1", "--", "true"]);
    assert_eq!(second.code, 1, "{}{}", second.stdout, second.stderr);
    assert!(
        second.stderr.contains("ws/session-active"),
        "{}",
        second.stderr
    );

    std::fs::write(&stop, "").unwrap();
    wait_until("the scope to go", || {
        !Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &unit])
            .status()
            .is_ok_and(|s| s.success())
    });
    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert_eq!(text(row(&doc, "w1"), &["verdict"]), "candidate", "{doc:?}");
    assert_eq!(
        session_of(&sb, &id).as_deref(),
        Some(unit.as_str()),
        "a report writes nothing"
    );

    // An acting run records the release, then takes it.
    let doc = report(&sb, &["--yes", "--released-only", "--grace", "24h"]);
    let acted = get(&doc, &["actions"]).as_array().unwrap();
    assert_eq!(text(&acted[0], &["result"]), "quarantined", "{doc:?}");
    let record = sb.record(&id);
    assert!(record.as_object().unwrap().get("released_at").is_some());
    assert!(record.as_object().unwrap().get("session").is_none());
}

#[test]
fn an_unreleased_but_otherwise_stale_workspace_is_approve_and_ws_release_approves_it() {
    if !sudo_ok("approve") {
        return;
    }
    let sb = Sandbox::new("ws-approve");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert_eq!(text(row(&doc, "w1"), &["verdict"]), "approve", "{doc:?}");
    let human = sb.ckpt(&[
        "ws",
        "reclaim",
        "--stale",
        "--dry-run",
        "--sudo-scan",
        "--idle",
        "0s",
        "--released-only",
    ]);
    assert!(human.stdout.contains("ASK   w1"), "{}", human.stdout);
    assert!(
        human.stdout.contains("`ckpt ws release w1` approves it"),
        "{}",
        human.stdout
    );
    // --yes leaves it alone until it is approved.
    let doc = report(&sb, &["--yes", "--released-only"]);
    assert!(get(&doc, &["actions"]).as_array().unwrap().is_empty());
    assert!(tree.join("target").exists());
    assert_eq!(sb.ckpt(&["ws", "release", "w1"]).code, 0);
    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert_eq!(text(row(&doc, "w1"), &["verdict"]), "candidate");
}

#[test]
fn ws_run_refuses_a_quarantined_workspace_and_names_move_back() {
    if !user_systemd("run-quarantined") || !sudo_ok("run-quarantined") {
        return;
    }
    let sb = Sandbox::new("ws-run-quarantined");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let doc = report(&sb, &["--yes", "--grace", "24h"]);
    assert_eq!(
        text(&get(&doc, &["actions"]).as_array().unwrap()[0], &["result"]),
        "quarantined"
    );
    let out = sb.ckpt(&["ws", "run", "w1", "--", "true"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/not-ready"), "{}", out.stderr);
    assert!(out.stderr.contains("--move-back"), "{}", out.stderr);
}

#[test]
fn ws_run_needs_the_command_after_a_double_dash() {
    let sb = Sandbox::new("ws-run-usage");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let out: Out = sb.ckpt(&["ws", "run", "w1"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    let out = sb.ckpt(&["ws", "run", "w1", "codex"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
}

/// The command owns stdout, so `--json` (one document and nothing else on
/// stdout) cannot be kept: it is refused before anything runs or is recorded.
/// A `--json` after `--` is the command's own argument.
#[test]
fn ws_run_refuses_json_and_leaves_one_after_the_double_dash_to_the_command() {
    let sb = Sandbox::new("ws-run-json");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let out: Out = sb.ckpt(&["ws", "run", "w1", "--json", "--", "touch", "ran"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["code"]), "cli/usage");
    assert!(
        text(&doc, &["message"]).contains("--json"),
        "{}",
        out.stdout
    );
    assert!(!tree.join("ran").exists(), "the command ran");
    assert!(session_of(&sb, &id).is_none());
    if !user_systemd("run-json-after-dash") {
        return;
    }
    let out = sb.ckpt(&["ws", "run", "w1", "--", "echo", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout, "--json\n");
}

/// PR #37 review, finding 1: in the gap between the session being recorded
/// and systemd creating the scope, the session is live (its runner is), so
/// a second `ws run` refuses and a report says in session.
#[test]
fn a_session_is_live_before_its_scope_exists() {
    if !user_systemd("startup-gap") || !sudo_ok("startup-gap") {
        return;
    }
    let sb = Sandbox::new("ws-run-gap");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    // A systemd-run that takes its time before doing its job.
    let slow = sb.0.join("slowbin");
    std::fs::create_dir_all(&slow).unwrap();
    let real = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v systemd-run"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    ws_sandbox::write(
        &slow,
        "systemd-run",
        &format!("#!/bin/sh\nsleep 3\nexec {} \"$@\"\n", real.trim()),
    );
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        slow.join("systemd-run"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        slow.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut first = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "run", "w1", "--", "true"])
        .env("PATH", &path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the session to be recorded", || {
        session_of(&sb, &id).is_some()
    });
    let second = sb.ckpt(&["ws", "run", "w1", "--", "true"]);
    assert_eq!(second.code, 1, "{}{}", second.stdout, second.stderr);
    assert!(
        second.stderr.contains("ws/session-active"),
        "{}",
        second.stderr
    );
    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert!(
        codes(row(&doc, "w1")).contains(&"stale/in-session".to_string()),
        "{doc:?}"
    );
    assert!(first.wait().unwrap().success());
    assert!(released(&sb, &id), "released once it really ended");
}

/// Finding 2: `ws release --undo` keeps the workspace even after a session
/// ended without anyone recording it.
#[test]
fn undo_takes_back_the_release_an_ended_session_implies() {
    if !user_systemd("undo-ended") || !sudo_ok("undo-ended") {
        return;
    }
    let sb = Sandbox::new("ws-run-undo");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let stop = sb.0.join("stop");
    let script = format!(
        "(while [ ! -e {} ]; do sleep 0.1; done) </dev/null >/dev/null 2>&1 & exit 0",
        ws_sandbox::sh_quote(stop.to_str().unwrap())
    );
    assert_eq!(
        sb.ckpt(&["ws", "run", "w1", "--", "sh", "-c", &script])
            .code,
        0
    );
    let unit = session_of(&sb, &id).unwrap();
    std::fs::write(&stop, "").unwrap();
    wait_until("the scope to go", || {
        !Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &unit])
            .status()
            .is_ok_and(|s| s.success())
    });
    assert_eq!(sb.ckpt(&["ws", "release", "w1", "--undo"]).code, 0);
    assert_eq!(session_of(&sb, &id), None);
    assert!(!released(&sb, &id));
    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert_eq!(text(row(&doc, "w1"), &["verdict"]), "approve", "{doc:?}");
}

/// Finding 3: a command that never starts records nothing.
#[test]
fn a_command_that_never_starts_records_nothing() {
    if !user_systemd("never-starts") {
        return;
    }
    let sb = Sandbox::new("ws-run-nostart");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    assert_eq!(sb.ckpt(&["ws", "release", "w1"]).code, 0);
    let before = sb.record(&id);
    let out = sb.ckpt(&["ws", "run", "w1", "--", "/nonexistent/agent"]);
    assert_eq!(out.code, 127, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("did not start"), "{}", out.stderr);
    let after = sb.record(&id);
    assert_eq!(session_of(&sb, &id), None);
    assert_eq!(
        text(&after, &["released_at"]),
        text(&before, &["released_at"]),
        "the release it replaced is back"
    );
}

/// Finding 6: `ws run` refuses a tree that is no longer the workspace's.
#[test]
fn ws_run_refuses_a_tree_whose_marker_does_not_agree() {
    let sb = Sandbox::new("ws-run-marker");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    std::fs::remove_file(tree.join(".checkpoint-workspace")).unwrap();
    let out = sb.ckpt(&["ws", "run", "w1", "--", "true"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/marker-mismatch"), "{}", out.stderr);
}

/// Re-review A: a script the shell finds but cannot run (a bad interpreter)
/// never started either.
#[test]
fn a_script_that_cannot_be_executed_records_nothing() {
    if !user_systemd("bad-interpreter") {
        return;
    }
    let sb = Sandbox::new("ws-run-badinterp");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    ws_sandbox::write(&tree, "broken.sh", "#!/nonexistent/interpreter\n");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        tree.join("broken.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    // A script without its execute bit, too: the shell refuses both before
    // the start marker, so neither reads as a session that ran.
    ws_sandbox::write(&tree, "plain.sh", "#!/bin/sh\necho never\n");
    for script in ["./broken.sh", "./plain.sh"] {
        let out = sb.ckpt(&["ws", "run", "w1", "--", script]);
        assert!(
            matches!(out.code, 126 | 127),
            "{script}: {}{}",
            out.stdout,
            out.stderr
        );
        assert!(
            out.stderr.contains("did not start"),
            "{script}: {}",
            out.stderr
        );
        assert_eq!(session_of(&sb, &id), None);
        assert!(!released(&sb, &id));
    }
}

/// H121: a command that started is a session, whatever its exit status. A
/// shell whose last command was not found exits 127; that is an ended
/// session (a release), not one that never started.
#[test]
fn a_started_command_that_exits_127_is_a_session_that_ended() {
    if !user_systemd("started-127") {
        return;
    }
    for code in ["126", "127"] {
        let sb = Sandbox::new("ws-run-127");
        let tree = sb.tree("w1");
        let id = sb.adopt(&tree);
        let out = sb.ckpt(&["ws", "run", "w1", "--", "sh", "-c", &format!("exit {code}")]);
        assert_eq!(out.code.to_string(), code, "{}{}", out.stdout, out.stderr);
        assert!(
            !out.stderr.contains("did not start"),
            "{code}: {}",
            out.stderr
        );
        assert!(out.stderr.contains("released"), "{code}: {}", out.stderr);
        assert_eq!(session_of(&sb, &id), None);
        assert!(released(&sb, &id), "{code}: its end is a release");
    }
}

/// H121: `ws release --undo` during a session whose command then exits 127
/// keeps the workspace. The session was read as never started and the
/// release it had replaced was put back, so the undo was lost.
#[test]
fn undo_during_a_session_that_ends_127_keeps_the_workspace() {
    if !user_systemd("undo-127") {
        return;
    }
    let sb = Sandbox::new("ws-run-undo-127");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    assert_eq!(sb.ckpt(&["ws", "release", "w1"]).code, 0);
    let stop = sb.0.join("stop");
    let script = format!(
        "while [ ! -e {} ]; do sleep 0.1; done; exit 127",
        ws_sandbox::sh_quote(stop.to_str().unwrap())
    );
    let mut run = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "run", "w1", "--", "sh", "-c", &script])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the session to be recorded", || {
        session_of(&sb, &id).is_some()
    });
    assert!(!released(&sb, &id), "a session is use");
    let undo = sb.ckpt(&["ws", "release", "w1", "--undo"]);
    assert_eq!(undo.code, 0, "{}{}", undo.stdout, undo.stderr);
    std::fs::write(&stop, "").unwrap();
    assert_eq!(run.wait().unwrap().code(), Some(127));
    assert_eq!(session_of(&sb, &id), None);
    assert!(
        !released(&sb, &id),
        "the undo made during the session holds"
    );
}

/// A `systemctl` that never answers is stopped after its deadline, and the
/// session is cannot-tell: never ended, never released. Without the
/// deadline the run waited for good, holding the stale-run lock.
#[test]
fn a_systemctl_that_never_answers_is_cannot_tell_never_ended() {
    if !user_systemd("systemctl-hang") {
        return;
    }
    let sb = Sandbox::new("ws-run-systemctl-hang");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let stop = sb.0.join("stop");
    let script = format!(
        "(while [ ! -e {} ]; do sleep 0.1; done) </dev/null >/dev/null 2>&1 & exit 0",
        ws_sandbox::sh_quote(stop.to_str().unwrap())
    );
    let out = sb.ckpt(&["ws", "run", "w1", "--", "sh", "-c", &script]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let unit = session_of(&sb, &id).unwrap();
    // The session's processes end; only systemd could say so, and it hangs.
    std::fs::write(&stop, "").unwrap();
    wait_until("the scope to go", || {
        !Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &unit])
            .status()
            .is_ok_and(|s| s.success())
    });
    let bin = ws_sandbox::hanging(&sb, "systemctl");
    let env = [("CKPT_SUBPROCESS_TIMEOUT_SECS", "1")];
    for mode in ["--dry-run", "--yes"] {
        let out = ws_sandbox::ckpt_bounded(
            &sb,
            &bin,
            &env,
            &["ws", "reclaim", "--stale", mode, "--idle", "0s", "--json"],
            Duration::from_secs(30),
        );
        assert_eq!(out.code, 3, "{mode}: {}{}", out.stdout, out.stderr);
        let doc = json(&out);
        assert!(
            codes(row(&doc, "w1")).contains(&"stale/session-unknown".to_string()),
            "{mode}: {doc:?}"
        );
        assert_eq!(session_of(&sb, &id).as_deref(), Some(unit.as_str()));
        assert!(!released(&sb, &id), "{mode}");
    }
}

/// Re-review C: `ws release --undo` while the session runs keeps the
/// workspace after the session ends.
#[test]
fn undo_during_a_running_session_keeps_the_workspace_after_it_ends() {
    if !user_systemd("undo-running") || !sudo_ok("undo-running") {
        return;
    }
    let sb = Sandbox::new("ws-run-undo-running");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let stop = sb.0.join("stop");
    let script = format!(
        "(while [ ! -e {} ]; do sleep 0.1; done) </dev/null >/dev/null 2>&1 & exit 0",
        ws_sandbox::sh_quote(stop.to_str().unwrap())
    );
    assert_eq!(
        sb.ckpt(&["ws", "run", "w1", "--", "sh", "-c", &script])
            .code,
        0
    );
    let unit = session_of(&sb, &id).unwrap();
    assert_eq!(sb.ckpt(&["ws", "release", "w1", "--undo"]).code, 0);
    std::fs::write(&stop, "").unwrap();
    wait_until("the scope to go", || {
        !Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &unit])
            .status()
            .is_ok_and(|s| s.success())
    });
    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert_eq!(text(row(&doc, "w1"), &["verdict"]), "approve", "{doc:?}");
    let doc = report(&sb, &["--yes", "--released-only"]);
    assert!(
        get(&doc, &["actions"]).as_array().unwrap().is_empty(),
        "{doc:?}"
    );
    assert!(!released(&sb, &id));
}

/// PR #37 re-review: another `ws run` sweeping start markers while a long
/// session runs must not make that session read as "never started". The
/// marker is consumed as soon as the command starts, and a scope that still
/// holds processes is never abandoned.
#[test]
fn a_long_session_survives_another_run_sweeping_markers() {
    if !user_systemd("sweep-live") || !sudo_ok("sweep-live") {
        return;
    }
    let sb = Sandbox::new("ws-run-sweep");
    let first = sb.tree("w1");
    let id = sb.adopt(&first);
    let second = sb.tree("w2");
    sb.adopt(&second);
    assert_eq!(sb.ckpt(&["ws", "release", "w1"]).code, 0);
    let go = sb.0.join("go");
    let stop = sb.0.join("stop");
    let script = format!(
        "while [ ! -e {go} ]; do sleep 0.1; done; (while [ ! -e {stop} ]; do sleep 0.1; done) </dev/null >/dev/null 2>&1 & exit 0",
        go = ws_sandbox::sh_quote(go.to_str().unwrap()),
        stop = ws_sandbox::sh_quote(stop.to_str().unwrap())
    );
    let mut long = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "run", "w1", "--", "sh", "-c", &script])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the session to be recorded", || {
        session_of(&sb, &id).is_some()
    });
    let unit = session_of(&sb, &id).unwrap();
    let markers = sb.store().join("workspaces");
    wait_until("the start marker to be consumed", || {
        !markers.join(format!(".{unit}.started")).exists()
    });
    // Another run in the same store (which sweeps markers) meanwhile.
    assert_eq!(sb.ckpt(&["ws", "run", "w2", "--", "true"]).code, 0);
    std::fs::write(&go, "").unwrap();
    assert!(long.wait().unwrap().success());
    // Its child is still in the scope: in session, not abandoned.
    assert_eq!(session_of(&sb, &id).as_deref(), Some(unit.as_str()));
    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert!(
        codes(row(&doc, "w1")).contains(&"stale/in-session".to_string()),
        "{doc:?}"
    );
    std::fs::write(&stop, "").unwrap();
    wait_until("the scope to go", || {
        !Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &unit])
            .status()
            .is_ok_and(|s| s.success())
    });
    let doc = report(&sb, &["--dry-run", "--released-only"]);
    assert_eq!(text(row(&doc, "w1"), &["verdict"]), "candidate", "{doc:?}");
}
