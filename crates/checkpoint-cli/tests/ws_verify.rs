//! `ws list` / `ws status` flag a workspace `ws new` made without a sync once
//! the machine has restarted, and `ws verify` checks it (HAZARDS H168 (c)).
//!
//! A restart is shown to ckpt through `CHECKPOINT_TEST_BOOT_ID`, which only
//! counts with `CHECKPOINT_ALLOW_CRASH_POINTS=1` (no crash point is armed).
//! A tear git cannot see is made by writing zeros over a file at its own
//! size and putting its mtime back, with `core.trustctime` off so that the
//! ctime the write moved does not give it away either: what a power loss
//! leaves when the inode's stat survived and its data did not.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::os::unix::fs::PermissionsExt;

use support::{text, World};

fn boot(id: &str) -> Vec<(&'static str, String)> {
    vec![
        ("CHECKPOINT_ALLOW_CRASH_POINTS", "1".to_string()),
        ("CHECKPOINT_TEST_BOOT_ID", id.to_string()),
    ]
}

fn risk(w: &World, boot_id: &str) -> String {
    let out = w.ckpt_env(&boot(boot_id), &["ws", "list", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let list = out.json();
    let rows = support::get(&list, &["workspaces"])
        .as_array()
        .expect("workspaces");
    let row = rows
        .iter()
        .find(|r| text(r, &["state"]) == "ready")
        .expect("a ready workspace");
    support::get(row, &["torn_risk"])
        .as_str()
        .map_or_else(|| "none".to_string(), str::to_string)
}

fn differs(doc: &checkpoint_format::JsonValue) -> Vec<String> {
    support::get(doc, &["differs"])
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// Run every advice line (`mv -- ... && git ... checkout -- ...`) the text
/// view printed.
fn run_advice(stdout: &str) {
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|l| l.trim_start().starts_with("mv -- "))
        .collect();
    assert!(!lines.is_empty(), "no restore command in: {stdout}");
    for line in lines {
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(line.trim())
            .status()
            .unwrap();
        assert!(status.success(), "{line}");
    }
}

fn new_in_boot_a(w: &World) {
    let out = w.ckpt_env(&boot("boot-A"), &["ws", "new", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// Make the index trust the tree's stat data the way it does once `ws new`
/// is a second or more in the past: entries written in the same second as
/// the index are "racily clean" and git compares their bytes, so a change
/// made now would be seen. `core.trustctime` off, so the ctime a tear moves
/// does not give it away either.
fn settle(w: &World) {
    let ws = w.ws("agent");
    w.git(&ws, &["config", "core.trustctime", "false"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    w.git(&ws, &["update-index", "-q", "--refresh"]);
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// Zeros over `rel` at its size, its mtime put back: git still calls it
/// unmodified once [`settle`]d.
fn tear(w: &World, rel: &str) {
    let path = w.ws("agent").join(rel);
    let meta = std::fs::metadata(&path).unwrap();
    let mtime = meta.modified().unwrap();
    std::fs::write(&path, vec![0u8; meta.len() as usize]).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

#[test]
fn a_restart_flags_an_unsynced_workspace_until_verify_clears_it() {
    let w = World::new("verify-flag");
    new_in_boot_a(&w);
    assert_eq!(risk(&w, "boot-A"), "none", "the same boot is not flagged");
    assert_eq!(risk(&w, "boot-B"), "restarted");

    let ws = w.ws("agent");
    let out = w.ckpt_env(
        &boot("boot-B"),
        &["ws", "status", ws.to_str().unwrap(), "--json"],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["torn_risk"]), "restarted");
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "status", ws.to_str().unwrap()]);
    assert!(out.stdout.contains("POSSIBLY TORN"), "{}", out.stdout);
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "list"]);
    assert!(
        out.stdout.contains("POSSIBLY TORN") && out.stdout.contains("ckpt ws verify agent"),
        "{}",
        out.stdout
    );

    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(&doc, &["action"]), "verified");
    let checked = support::get(&doc, &["checked"]).as_int().unwrap();
    let synced = support::get(&doc, &["synced"]).as_int().unwrap();
    assert!(
        checked >= 5,
        "every tracked regular file is checked: {doc:?}"
    );
    assert_eq!(checked, synced, "every checked file is synced");
    assert_ne!(
        text(&doc, &["workspace", "create", "tree_verified_at"]),
        "",
        "{doc:?}"
    );

    assert_eq!(risk(&w, "boot-B"), "none", "verified: no longer flagged");
    assert_eq!(risk(&w, "boot-C"), "none", "nor after another restart");
    let out = w.ckpt_env(&boot("boot-C"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["action"]), "nothing_to_do");
}

#[test]
fn a_synced_workspace_is_never_flagged() {
    let w = World::new("verify-synced");
    let out = w.ckpt_env(&boot("boot-A"), &["ws", "new", "agent", "--sync", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(risk(&w, "boot-B"), "none");
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["action"]), "nothing_to_do");
}

#[test]
fn a_file_that_differs_unseen_is_named_and_its_bytes_are_kept() {
    // Zeros at the file's size with its mtime put back: a tear, or a write
    // git's stat check missed. Nothing tells the two apart, so nothing is
    // deleted: the advice keeps the current bytes aside.
    let w = World::new("verify-differs");
    new_in_boot_a(&w);
    let ws = w.ws("agent");
    settle(&w);
    tear(&w, "README.md");
    assert_eq!(
        w.git(&ws, &["status", "--porcelain"]),
        "",
        "git must not see the difference for this test to mean anything"
    );

    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(&doc, &["action"]), "differs");
    assert_eq!(differs(&doc), ["README.md"]);
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
    assert_eq!(
        std::fs::read(ws.join("README.md")).unwrap(),
        vec![0u8; 12],
        "the file is left as it is"
    );

    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent"]);
    assert_eq!(out.code, 1);
    assert!(
        !out.stdout.contains("rm "),
        "never advises deleting: {}",
        out.stdout
    );
    run_advice(&out.stdout);
    assert_eq!(
        std::fs::read_to_string(ws.join("README.md")).unwrap(),
        "the project\n"
    );
    let aside: Vec<_> = std::fs::read_dir(&ws)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("README.md.ckpt-differs-")
        })
        .collect();
    assert_eq!(aside.len(), 1, "the current bytes are kept aside");
    assert_eq!(std::fs::read(aside[0].path()).unwrap(), vec![0u8; 12]);
    std::fs::remove_file(aside[0].path()).unwrap();
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["action"]), "verified");
}

#[test]
fn names_stdin_paths_would_misread_are_checked_as_themselves() {
    // `--stdin-paths` unquotes a line starting with `"` and strips a CR: a
    // differing `"a"` must not be hashed as the intact `a`, nor `b\r` as `b`.
    let w = World::new("verify-names");
    let proj = w.proj();
    for name in ["a", "\"a\"", "b", "b\r", "pattern:(glob)*"] {
        support::write(&proj, name, "same bytes\n");
    }
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "odd names"]);
    new_in_boot_a(&w);
    let ws = w.ws("agent");
    settle(&w);
    tear(&w, "\"a\"");
    tear(&w, "b\r");
    assert_eq!(
        w.git(&ws, &["status", "--porcelain"]),
        "",
        "git must not see them"
    );
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    let mut found = differs(&doc);
    found.sort();
    assert_eq!(found, ["\"a\"", "b\r"]);
}

#[test]
fn files_git_does_not_watch_are_left_alone() {
    let w = World::new("verify-unwatched");
    new_in_boot_a(&w);
    let ws = w.ws("agent");
    w.git(&ws, &["update-index", "--skip-worktree", "two.txt"]);
    w.git(&ws, &["update-index", "--assume-unchanged", "empty.txt"]);
    support::write(&ws, "two.txt", "a local edit git was told to ignore\n");
    support::write(&ws, "empty.txt", "another\n");
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(&doc, &["action"]), "verified");
    assert_eq!(support::get(&doc, &["unwatched"]).as_int(), Some(2));
}

#[test]
fn a_file_that_cannot_be_looked_at_refuses_and_records_nothing() {
    let w = World::new("verify-unreadable");
    new_in_boot_a(&w);
    let ws = w.ws("agent");
    let dir = ws.join("src/deep");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_ne!(
        out.json()
            .as_object()
            .and_then(|o| o.get("action"))
            .and_then(|a| a.as_str()),
        Some("verified")
    );
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn a_file_rewritten_between_the_check_and_the_sync_records_nothing() {
    let w = World::new("verify-swap");
    new_in_boot_a(&w);
    settle(&w);
    let signal = w.base.join("pause.signal");
    let release = w.base.join("pause.release");
    let mut command = w.ckpt_command(&["ws", "verify", "agent", "--json"]);
    for (k, v) in boot("boot-B") {
        command.env(k, v);
    }
    command
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "ws-verify:hashed-before-sync")
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !signal.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the pause was never reached"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Same size, mtime put back: git still calls it unmodified, but its
    // ctime moved, so the bytes made durable are not the ones checked.
    settle(&w);
    tear(&w, "README.md");
    std::fs::write(&release, "").unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(3),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = checkpoint_format::parse_json_bytes(stdout.as_bytes()).unwrap();
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn an_edited_file_is_left_to_git_and_does_not_stop_the_verify() {
    let w = World::new("verify-edited");
    new_in_boot_a(&w);
    let ws = w.ws("agent");
    support::write(&ws, "two.txt", "an agent's edit\n");
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(&doc, &["action"]), "verified");
    assert_eq!(support::get(&doc, &["modified"]).as_int(), Some(1));
    assert_eq!(
        std::fs::read_to_string(ws.join("two.txt")).unwrap(),
        "an agent's edit\n",
        "the edit is untouched"
    );
}
