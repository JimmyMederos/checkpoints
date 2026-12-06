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

/// The advice lines (`mkdir -- ... && mv -- ... && git ... checkout-index
/// -u -- ...`) the text view printed.
fn advice(stdout: &str) -> Vec<String> {
    let lines: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("mkdir -- "))
        .map(str::to_string)
        .collect();
    assert!(!lines.is_empty(), "no restore command in: {stdout}");
    lines
}

fn sh(line: &str) -> bool {
    std::process::Command::new("sh")
        .arg("-c")
        .arg(line)
        .status()
        .unwrap()
        .success()
}

/// Run every advice line the text view printed; each must succeed.
fn run_advice(stdout: &str) {
    for line in advice(stdout) {
        assert!(sh(&line), "{line}");
    }
}

/// `ws verify --json` in boot-B with the given pause points armed (list
/// mode when more than one); `at(point)` runs while it waits at each.
fn verify_paused(
    w: &World,
    points: &[&str],
    mut at: impl FnMut(&str),
) -> (Option<i32>, checkpoint_format::JsonValue) {
    let signal = w.base.join("pause.signal");
    let release = w.base.join("pause.release");
    let mut command = w.ckpt_command(&["ws", "verify", "agent", "--json"]);
    for (k, v) in boot("boot-B") {
        command.env(k, v);
    }
    command
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", points.join(","))
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().unwrap();
    let suffix = |point: &str| {
        if points.len() > 1 {
            format!(".{point}")
        } else {
            String::new()
        }
    };
    // A run may end before a later point (it saw the change already): the
    // remaining points are not waited for.
    'points: for point in points {
        let engaged = std::path::PathBuf::from(format!("{}{}", signal.display(), suffix(point)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !engaged.exists() {
            if child.try_wait().unwrap().is_some() {
                break 'points;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the pause at {point} was never reached"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        at(point);
        std::fs::write(format!("{}{}", release.display(), suffix(point)), "").unwrap();
    }
    // Bounded: a run that blocks (a regression) fails the test, not hangs it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ws verify did not finish within 60 s");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let doc = checkpoint_format::parse_json_bytes(stdout.as_bytes()).unwrap_or_else(|_| {
        panic!(
            "not a document: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code(), doc)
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
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        out.stdout.split_inclusive('\n').find(|line| line.contains("POSSIBLY TORN")),
        Some("      POSSIBLY TORN: `ws new` did not sync this tree and the machine has restarted since; a file a power loss              tore can look unmodified to git. `ckpt ws verify agent` checks every file\n")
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
    assert_eq!(
        std::fs::read(aside[0].path().join("README.md")).unwrap(),
        vec![0u8; 12]
    );
    std::fs::remove_dir_all(aside[0].path()).unwrap();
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
    // Same size, mtime put back: git still calls it unmodified, but its
    // ctime moved, so the bytes made durable are not the ones checked.
    let (code, doc) = verify_paused(&w, &["ws-verify:hashed-before-sync"], |_| {
        tear(&w, "README.md")
    });
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn a_directory_swapped_for_a_link_and_back_records_nothing() {
    // The sync would reach another directory's file through the link, and
    // the original, put back before the last look, has its old identity:
    // only binding each synced handle to the file checked sees it.
    let w = World::new("verify-dir-swap");
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    let elsewhere = w.base.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("deep/a/b")).unwrap();
    std::fs::write(elsewhere.join("deep/a/b/c.txt"), "deep\n").unwrap();
    std::fs::write(elsewhere.join("main.rs"), "x\n").unwrap();
    let src = ws.join("src");
    let aside = ws.join("src.aside");
    let (code, doc) = verify_paused(
        &w,
        &[
            "ws-verify:hashed-before-sync",
            "ws-verify:synced-before-recheck",
        ],
        |point| {
            if point == "ws-verify:hashed-before-sync" {
                std::fs::rename(&src, &aside).unwrap();
                std::os::unix::fs::symlink(&elsewhere, &src).unwrap();
            } else {
                std::fs::remove_file(&src).unwrap();
                std::fs::rename(&aside, &src).unwrap();
            }
        },
    );
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn a_file_swapped_for_a_link_and_back_records_nothing() {
    // Its directory never changes; only the file is a link to another one
    // while the sync runs, and is put back before the last look.
    let w = World::new("verify-file-swap");
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    let other = w.base.join("other-readme");
    std::fs::write(&other, "the project\n").unwrap();
    let file = ws.join("README.md");
    let aside = w.base.join("README.md.aside");
    let (code, doc) = verify_paused(
        &w,
        &[
            "ws-verify:hashed-before-sync",
            "ws-verify:synced-before-recheck",
        ],
        |point| {
            if point == "ws-verify:hashed-before-sync" {
                std::fs::rename(&file, &aside).unwrap();
                std::os::unix::fs::symlink(&other, &file).unwrap();
            } else {
                std::fs::remove_file(&file).unwrap();
                std::fs::rename(&aside, &file).unwrap();
            }
        },
    );
    if std::fs::symlink_metadata(&file)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        std::fs::remove_file(&file).unwrap();
        std::fs::rename(&aside, &file).unwrap();
    }
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn a_file_git_starts_watching_during_the_run_records_nothing() {
    // An assume-unchanged file whose bytes differ is left out; made watched
    // while the run waits, it must be checked, so the run records nothing.
    let w = World::new("verify-rewatch");
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    w.git(&ws, &["update-index", "--assume-unchanged", "README.md"]);
    tear(&w, "README.md");
    let (code, doc) = verify_paused(&w, &["ws-verify:hashed-before-sync"], |_| {
        w.git(&ws, &["update-index", "--no-assume-unchanged", "README.md"]);
    });
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn the_advice_never_overwrites_a_name_that_is_taken() {
    // A file or a directory at the name the bytes would be kept under: the
    // advice stops before it removes anything (a directory there must not
    // take the link inside it and let the rest run).
    for occupant in ["file", "dir"] {
        let w = World::new(&format!("verify-collide-{occupant}"));
        new_in_boot_a(&w);
        settle(&w);
        let ws = w.ws("agent");
        tear(&w, "README.md");
        let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let line = advice(&out.stdout).remove(0);
        // The first quoted argument, `mkdir`'s, is the name the bytes go to.
        let quoted: Vec<&str> = line.split('\'').skip(1).step_by(2).collect();
        let taken = std::path::PathBuf::from(quoted[0]);
        assert!(taken.starts_with(&ws), "{line}");
        if occupant == "file" {
            std::fs::write(&taken, "someone's file\n").unwrap();
        } else {
            std::fs::create_dir(&taken).unwrap();
        }
        assert!(!sh(&line), "the advice must stop on a taken name: {line}");
        if occupant == "file" {
            assert_eq!(std::fs::read_to_string(&taken).unwrap(), "someone's file\n");
        } else {
            assert_eq!(std::fs::read_dir(&taken).unwrap().count(), 0, "{line}");
        }
        assert_eq!(
            std::fs::read(ws.join("README.md")).unwrap(),
            vec![0u8; 12],
            "nothing removed"
        );
    }
}

#[test]
fn bytes_hashed_through_a_swapped_directory_are_not_called_the_files() {
    // src/main.rs differs unseen. While the run hashes, src is a link to a
    // clean copy; it is put back before the sync. The bytes hashed were the
    // copy's, so the run must not call the tree verified.
    let w = World::new("verify-hash-swap");
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    tear(&w, "src/main.rs");
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
    let clean = w.base.join("clean-src");
    std::fs::create_dir_all(clean.join("deep/a/b")).unwrap();
    std::fs::copy(w.proj().join("src/main.rs"), clean.join("main.rs")).unwrap();
    std::fs::copy(
        w.proj().join("src/deep/a/b/c.txt"),
        clean.join("deep/a/b/c.txt"),
    )
    .unwrap();
    let src = ws.join("src");
    let aside = ws.join("src.aside");
    let mut restored = false;
    let (code, doc) = verify_paused(
        &w,
        &[
            "ws-verify:listed-before-hash",
            "ws-verify:hashed-before-sync",
        ],
        |point| {
            if point == "ws-verify:listed-before-hash" {
                std::fs::rename(&src, &aside).unwrap();
                std::os::unix::fs::symlink(&clean, &src).unwrap();
            } else {
                std::fs::remove_file(&src).unwrap();
                std::fs::rename(&aside, &src).unwrap();
                restored = true;
            }
        },
    );
    assert!(
        restored,
        "the run must reach the sync with src put back, or this tests only a visible link: \
         {doc:?}"
    );
    if std::fs::symlink_metadata(&src)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        std::fs::remove_file(&src).unwrap();
        std::fs::rename(&aside, &src).unwrap();
    }
    assert_ne!(text(&doc, &["action"]), "verified", "{doc:?}");
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(differs(&out.json()), ["src/main.rs"]);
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

#[test]
fn a_changed_end_of_line_rule_is_applied_not_bypassed() {
    // A blob committed with CRLF (the file was `-text`); then the rule
    // changes to `text` without the file or the index changing, so git's
    // stat check still calls it clean. git would store the bytes as LF now,
    // so they no longer give the blob: the raw bytes matching it must not
    // be taken for a match.
    let w = World::new("verify-eol");
    let proj = w.proj();
    support::write(&proj, "crlf.txt", "one\r\ntwo\r\n");
    support::write(
        &proj,
        ".gitattributes",
        "* text=auto\n*.md text eol=lf\n*.bin binary\ncrlf.txt -text\n",
    );
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "crlf"]);
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    let attributes = w.git(&ws, &["rev-parse", "--git-path", "info/attributes"]);
    let attributes = ws.join(attributes.trim());
    std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
    std::fs::write(&attributes, "crlf.txt text\n").unwrap();
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(differs(&out.json()), ["crlf.txt"]);
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn a_blob_staged_while_a_difference_is_found_is_a_change_not_a_verdict() {
    // README.md differs unseen; while the run waits before hashing, another
    // file gets a new blob staged (its bytes untouched). The comparison was
    // against an index that moved, so the run says changed, not differs.
    let w = World::new("verify-staged");
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    tear(&w, "README.md");
    let staged = w.base.join("staged.txt");
    std::fs::write(&staged, "staged\n").unwrap();
    let (code, doc) = verify_paused(&w, &["ws-verify:listed-before-hash"], |_| {
        let blob = w.git(&ws, &["hash-object", "-w", staged.to_str().unwrap()]);
        w.git(
            &ws,
            &[
                "update-index",
                "--cacheinfo",
                &format!("100644,{},two.txt", blob.trim()),
            ],
        );
    });
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn a_fifo_in_place_of_a_directory_does_not_hang_the_run() {
    // src is swapped for a fifo after the files are synced and before the
    // directories are: the run must see it is not the directory, not wait
    // for a writer.
    let w = World::new("verify-fifo");
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    let src = ws.join("src");
    let aside = ws.join("src.aside");
    let (code, doc) = verify_paused(&w, &["ws-verify:files-synced-before-dirs"], |_| {
        std::fs::rename(&src, &aside).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&src)
            .status()
            .unwrap()
            .success());
    });
    std::fs::remove_file(&src).unwrap();
    std::fs::rename(&aside, &src).unwrap();
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

/// Configure, in the workspace's repository, a clean filter `name` that
/// turns every byte stream into `filtered\n`.
fn filter_driver(w: &World, ws: &std::path::Path, name: &str) {
    w.git(
        ws,
        &[
            "config",
            &format!("filter.{name}.clean"),
            "sh -c 'cat >/dev/null; echo filtered'",
        ],
    );
}

fn info_attributes(w: &World, ws: &std::path::Path) -> std::path::PathBuf {
    let path = w.git(ws, &["rev-parse", "--git-path", "info/attributes"]);
    let path = ws.join(path.trim());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

#[test]
fn a_filter_named_like_an_attribute_state_refuses() {
    // `filter=unset` reads like `-filter` in `git check-attr` (and
    // `filter=set`, `filter=unspecified` like their states), but a driver of
    // that name filters: which conversion applies cannot be told, so the run
    // refuses and records nothing.
    for name in ["unset", "set", "unspecified"] {
        let w = World::new(&format!("verify-filter-{name}"));
        new_in_boot_a(&w);
        settle(&w);
        let ws = w.ws("agent");
        filter_driver(&w, &ws, name);
        std::fs::write(info_attributes(&w, &ws), format!("two.txt filter={name}\n")).unwrap();
        assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
        let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert!(
            format!("{}{}", out.stdout, out.stderr).contains("ws/verify-ambiguous-filter"),
            "{}{}",
            out.stdout,
            out.stderr
        );
        assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
    }
}

#[test]
fn a_filter_added_while_the_files_are_read_records_nothing() {
    // The attributes were read before the files; a filter rule added before
    // the bytes are hashed changes what git would store, so the run must
    // not record the earlier answer.
    let w = World::new("verify-filter-late");
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    filter_driver(&w, &ws, "late");
    let attributes = info_attributes(&w, &ws);
    let (code, doc) = verify_paused(&w, &["ws-verify:listed-before-hash"], |_| {
        std::fs::write(&attributes, "two.txt filter=late\n").unwrap();
    });
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn a_filter_swapped_for_another_while_the_files_are_read_records_nothing() {
    // `two.txt` goes through a filter that passes its bytes through, so it
    // matches; while the run waits after hashing, the rule names another
    // filter that would store something else. Which paths are filtered is
    // unchanged; what git would store is not, so nothing is recorded.
    let w = World::new("verify-filter-swap");
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    w.git(&ws, &["config", "filter.keep.clean", "cat"]);
    filter_driver(&w, &ws, "rewrite");
    let attributes = info_attributes(&w, &ws);
    std::fs::write(&attributes, "two.txt filter=keep\n").unwrap();
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
    let (code, doc) = verify_paused(&w, &["ws-verify:hashed-before-sync"], |_| {
        std::fs::write(&attributes, "two.txt filter=rewrite\n").unwrap();
    });
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}

#[test]
fn crlf_kept_in_the_index_under_text_auto_is_not_called_a_difference() {
    // A blob staged with CRLF, then `text=auto` applies to it: git's own
    // staging keeps the CRLF it finds in the index, so the checkout is
    // intact, though `git hash-object --path` alone would normalize it.
    let w = World::new("verify-auto-crlf");
    let proj = w.proj();
    support::write(&proj, "kept.txt", "one\r\ntwo\r\n");
    support::write(
        &proj,
        ".gitattributes",
        "* text=auto\n*.md text eol=lf\n*.bin binary\nkept.txt -text\n",
    );
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "crlf"]);
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    std::fs::write(info_attributes(&w, &ws), "kept.txt text=auto\n").unwrap();
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["action"]), "verified");
}

#[test]
fn text_spelled_unset_with_an_eol_rule_is_not_taken_for_binary() {
    // `check-attr` prints `unset` for `-text` and for `text=unset`; the
    // second leaves the action to `eol=lf`, which normalizes. A CRLF blob
    // under that rule is no longer what git would store.
    let w = World::new("verify-text-unset");
    let proj = w.proj();
    support::write(&proj, "crlf.txt", "one\r\ntwo\r\n");
    support::write(
        &proj,
        ".gitattributes",
        "* text=auto\n*.md text eol=lf\n*.bin binary\ncrlf.txt -text\n",
    );
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "crlf"]);
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    std::fs::write(info_attributes(&w, &ws), "crlf.txt text=unset eol=lf\n").unwrap();
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(differs(&out.json()), ["crlf.txt"]);
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");

    // `-text eol=lf` is binary: the same bytes are git's.
    std::fs::write(info_attributes(&w, &ws), "crlf.txt -text eol=lf\n").unwrap();
    let out = w.ckpt_env(&boot("boot-B"), &["ws", "verify", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["action"]), "verified");
}

#[test]
fn binary_respelled_as_text_unset_while_the_files_are_read_records_nothing() {
    // `-text eol=lf` (binary: the CRLF bytes are git's) becomes
    // `text=unset eol=lf` (normalized) after the hash. `check-attr` prints
    // the same for both; git's resolved action differs, so nothing is
    // recorded.
    let w = World::new("verify-text-respelled");
    let proj = w.proj();
    support::write(&proj, "crlf.txt", "one\r\ntwo\r\n");
    support::write(
        &proj,
        ".gitattributes",
        "* text=auto\n*.md text eol=lf\n*.bin binary\ncrlf.txt -text\n",
    );
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "crlf"]);
    new_in_boot_a(&w);
    settle(&w);
    let ws = w.ws("agent");
    let attributes = info_attributes(&w, &ws);
    std::fs::write(&attributes, "crlf.txt -text eol=lf\n").unwrap();
    let (code, doc) = verify_paused(&w, &["ws-verify:hashed-before-sync"], |_| {
        std::fs::write(&attributes, "crlf.txt text=unset eol=lf\n").unwrap();
    });
    assert_eq!(code, Some(3), "{doc:?}");
    assert_eq!(text(&doc, &["action"]), "changed");
    assert_eq!(risk(&w, "boot-B"), "restarted", "nothing recorded");
}
