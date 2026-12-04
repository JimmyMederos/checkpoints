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

fn new_in_boot_a(w: &World) {
    let out = w.ckpt_env(&boot("boot-A"), &["ws", "new", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// Zeros over `rel` at its size, its mtime put back: git still calls it
/// unmodified (with `core.trustctime` off).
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
fn a_torn_file_git_calls_unmodified_is_named_and_nothing_changes() {
    let w = World::new("verify-torn");
    new_in_boot_a(&w);
    let ws = w.ws("agent");
    w.git(&ws, &["config", "core.trustctime", "false"]);
    tear(&w, "README.md");
    assert_eq!(
        w.git(&ws, &["status", "--porcelain"]),
        "",
        "git must not see the tear for this test to mean anything"
    );

    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(&doc, &["action"]), "torn");
    let torn: Vec<&str> = support::get(&doc, &["torn"])
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(torn, ["README.md"]);
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
    assert_eq!(
        std::fs::read(ws.join("README.md")).unwrap(),
        vec![0u8; 12],
        "the torn file is left as it is"
    );

    // The advice works: delete, then check out from the index.
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent"]);
    assert_eq!(out.code, 1);
    let advice = out
        .stdout
        .lines()
        .find(|l| l.trim_start().starts_with("rm -- "))
        .unwrap_or_else(|| panic!("no restore command in: {}", out.stdout));
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(advice.trim())
        .status()
        .unwrap();
    assert!(status.success(), "{advice}");
    assert_eq!(
        std::fs::read_to_string(ws.join("README.md")).unwrap(),
        "the project\n"
    );
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["action"]), "verified");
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
