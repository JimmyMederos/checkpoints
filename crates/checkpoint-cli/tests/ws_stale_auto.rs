//! `ckpt ws reclaim --stale --yes` under auto-detected build output
//! (docs/HAZARDS.md H202): the quarantine frees the detected output, and with
//! it the fingerprints that made it output, so nothing after that may detect
//! again. A purge, and a quarantine resumed after a crash in its free, judge
//! by the policy the rescue was made under; and once the output is freed,
//! anything that appears where it was is held, never deleted unsaved.
//!
//! Like `ws_stale_lifecycle.rs`, these need `--sudo-scan` and therefore
//! passwordless sudo on Linux (SKIPPED loudly without it); Windows takes the
//! flag and needs nothing.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;
use ws_sandbox::{get, git, json, text, with_origin, write, Out, Sandbox};

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by cargo.\n";

fn sudo_ok(test: &str) -> bool {
    if cfg!(windows) {
        return true;
    }
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

fn sweep_args(grace: &str) -> Vec<&str> {
    vec![
        "ws",
        "reclaim",
        "--stale",
        "--yes",
        "--sudo-scan",
        "--idle",
        "0s",
        "--grace",
        grace,
        "--json",
    ]
}

/// Did a sweep leave the tree alone only because a process of the user's
/// could not be inspected for a moment (a short-lived `apport`, say)?
fn left_alone(out: &Out) -> bool {
    cfg!(target_os = "linux")
        && !out.stdout.contains("CRASH-POINT")
        && checkpoint_format::parse_json(&out.stdout).is_ok_and(|doc| {
            ["workspaces", "actions"].iter().any(|list| {
                get(&doc, &[list]).as_array().is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row.as_object()
                            .and_then(|o| o.get("uninspectable"))
                            .and_then(JsonValue::as_array)
                            .is_some_and(|named| !named.is_empty())
                    })
                })
            })
        })
}

/// One sweep, retried while it was left alone for that passing reason.
fn sweep(sb: &Sandbox, run: impl Fn() -> Out) -> Out {
    let mut out = run();
    for _ in 0..20 {
        if !left_alone(&out) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        out = run();
    }
    let _ = sb;
    out
}

/// What a sweep did to `name`.
fn result(out: &Out, name: &str) -> String {
    let doc = json(out);
    get(&doc, &["actions"])
        .as_array()
        .unwrap()
        .iter()
        .find(|a| text(a, &["workspace"]) == name)
        .map(|a| text(a, &["result"]).to_string())
        .unwrap_or_default()
}

/// A project with no `.ckptignore` and a linked worktree `w1` of it, adopted:
/// detected output (Cargo's and Node's) beside git-ignored work that is not
/// output.
fn world(tag: &str) -> (Sandbox, PathBuf, String) {
    let sb = Sandbox::new(tag);
    let main = sb.0.join("repos").join("main");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    write(
        &main,
        ".gitignore",
        "target/\nnode_modules/\n.env\nnotes/\n",
    );
    write(&main, "package.json", "{}\n");
    write(&main, "src/lib.rs", "pub fn a() {}\n");
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-q", "-m", "one"]);
    with_origin(&sb, &main, "main");
    let tree = sb.ws_dir().join("w1");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "w1", tree.to_str().unwrap()],
    );
    write(&tree, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&tree, "target/debug/app", &"x".repeat(10_000));
    write(&tree, "node_modules/left-pad/index.js", &"z".repeat(3_000));
    write(&tree, ".env", "SECRET=1\n");
    write(&tree, "notes/todo.md", "remember the milk\n");
    let id = sb.adopt(&tree);
    let doc = json(&sb.ckpt(&["ws", "status", tree.to_str().unwrap(), "--json"]));
    assert_eq!(text(&doc, &["policy", "source"]), "auto", "{doc:?}");
    (sb, tree, id)
}

/// The single tree in the trash area.
fn quarantined_tree(sb: &Sandbox) -> PathBuf {
    let trash = sb.ws_dir().join(".ckpt-trash");
    let mut entries: Vec<PathBuf> = fs::read_dir(&trash)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    entries.pop().unwrap()
}

/// What the rescue gives back: the work, and none of the output.
fn rescue_is_the_work(sb: &Sandbox, id: &str, dir: &Path) {
    let back = sb.restored(id, dir);
    let names: Vec<&str> = back.iter().map(|(n, _)| n.as_str()).collect();
    for kept in [".env", "notes/todo.md", "src/lib.rs"] {
        assert!(names.contains(&kept), "{kept} was not rescued: {names:?}");
    }
    assert!(
        names
            .iter()
            .all(|n| !n.starts_with("target/") && !n.starts_with("node_modules/")),
        "{names:?}"
    );
}

#[test]
fn a_purge_cannot_start_ignoring_unsaved_work_after_a_bom_parser_upgrade() {
    if !sudo_ok("BOM policy upgrade during quarantine") {
        return;
    }
    let (sb, _, id) = world("stale-bom-upgrade");
    let rule = "\u{feff}notes/\n";
    // The old reader treated the leading BOM as part of the first pattern.
    // Put it on line two to create exactly that rescue with today's reader.
    write(&sb.project(), ".ckptignore", &format!("# old\n{rule}"));
    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert_eq!(
        result(&out, "w1"),
        "quarantined",
        "{}{}",
        out.stdout,
        out.stderr
    );
    let held = quarantined_tree(&sb);
    let note = held.join("notes/todo.md");
    assert_eq!(fs::read_to_string(&note).unwrap(), "remember the milk\n");

    // Restore the original bytes and the raw digest an old binary recorded.
    write(&sb.project(), ".ckptignore", rule);
    let mut record = sb.record(&id).into_object().unwrap();
    record.set(
        "policy_hash",
        checkpoint_format::sha256_hex(rule.as_bytes()).into(),
    );
    fs::write(
        sb.store().join("workspaces").join(format!("{id}.json")),
        checkpoint_format::stringify_json(&record.into()).unwrap(),
    )
    .unwrap();
    fs::write(&note, "still working").unwrap();
    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert!(
        out.stdout.contains("ws/policy-changed"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(fs::read_to_string(&note).unwrap(), "still working");
}

/// The whole cycle under detection: quarantined (the output freed), then
/// purged. Before, every purge refused `ws/policy-changed`: detecting again
/// on the quarantined tree found the output gone.
#[test]
fn a_stale_tree_under_detection_is_quarantined_then_purged() {
    if !sudo_ok("auto quarantine and purge") {
        return;
    }
    let (sb, tree, id) = world("stale-auto-life");
    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert_eq!(
        result(&out, "w1"),
        "quarantined",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!tree.exists());
    let held = quarantined_tree(&sb);
    assert!(!held.join("target").exists() && !held.join("node_modules").exists());
    assert!(held.join(".env").exists(), "work is not output");

    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert_eq!(result(&out, "w1"), "purged", "{}{}", out.stdout, out.stderr);
    assert!(!held.exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
    rescue_is_the_work(&sb, &id, &sb.0.join("recovered"));
}

/// Once the output is freed nothing is detected again: a file that
/// appears where it was, even under a fresh fingerprint, is something new,
/// so the purge holds the tree instead of deleting it unsaved.
#[test]
fn what_appears_where_the_output_was_is_held_not_deleted() {
    if !sudo_ok("auto quarantine holds new output") {
        return;
    }
    let (sb, _tree, id) = world("stale-auto-held");
    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert_eq!(
        result(&out, "w1"),
        "quarantined",
        "{}{}",
        out.stdout,
        out.stderr
    );
    let held = quarantined_tree(&sb);
    write(&held, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&held, "target/notes-written-in-quarantine.md", "keep me\n");

    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert_eq!(result(&out, "w1"), "held", "{}{}", out.stdout, out.stderr);
    assert!(held.join("target/notes-written-in-quarantine.md").exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "held");
}

/// A quarantine killed while it frees the output, or after it freed all of
/// it but before its record, is finished by the next sweep under the policy
/// the rescue was made under, and purged by the one after. Before, both
/// refused `ws/policy-changed` for ever.
#[test]
fn a_quarantine_killed_while_freeing_detected_output_finishes() {
    if !sudo_ok("auto quarantine killed while freeing") {
        return;
    }
    for seam in [
        "ws-reclaim:quarantine-freed-record-unwritten",
        "ws-reclaim:quarantine-mid-free",
    ] {
        let (sb, _tree, id) = world("stale-auto-crash");
        let out = sweep(&sb, || sb.ckpt_crash(seam, &sweep_args("0s")));
        assert!(
            out.stdout.contains(&format!("CRASH-POINT {seam}")),
            "{seam}: {}{}",
            out.stdout,
            out.stderr
        );
        assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming", "{seam}");

        let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
        assert_eq!(
            text(&sb.record(&id), &["state"]),
            "quarantined",
            "{seam}: {}{}",
            out.stdout,
            out.stderr
        );
        // The record says the free had begun, which is what let it finish.
        assert_eq!(
            get(&sb.record(&id), &["reclaim", "freeing_started"]),
            &JsonValue::Bool(true),
            "{seam}"
        );
        let held = quarantined_tree(&sb);
        assert!(!held.join("target").exists(), "{seam}");
        assert!(!held.join("node_modules").exists(), "{seam}");

        let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
        assert_eq!(
            result(&out, "w1"),
            "purged",
            "{seam}: {}{}",
            out.stdout,
            out.stderr
        );
        rescue_is_the_work(&sb, &id, &sb.0.join("recovered"));
    }
}

/// Every file any rescue of `id` holds, as `(path, content)`: the head and,
/// for a split rescue, each part the record names.
fn everything_rescued(sb: &Sandbox, id: &str) -> Vec<(String, String)> {
    let record = sb.record(id);
    let mut tips: Vec<String> = get(&record, &["reclaim", "rescue_checkpoints"])
        .as_array()
        .map(|tips| {
            tips.iter()
                .filter_map(|t| t.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    tips.push(id.to_string());
    let mut all = Vec::new();
    for (n, tip) in tips.iter().enumerate() {
        all.extend(sb.restored(tip, &sb.0.join(format!("part-{n}"))));
    }
    all
}

/// A purge killed once its delete began, then something written where the
/// freed output was before the next sweep finishes the delete: that file is
/// saved before it is deleted. Killed again after that save (the rescue now
/// in two parts), a second file is saved the same way. Before, the finishing
/// delete read the detected roots back from the rescue and deleted both
/// unsaved.
#[test]
fn a_purge_killed_mid_delete_saves_what_appears_where_the_output_was() {
    if !sudo_ok("auto purge killed mid-delete") {
        return;
    }
    let (sb, _tree, id) = world("stale-auto-mid-delete");
    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert_eq!(
        result(&out, "w1"),
        "quarantined",
        "{}{}",
        out.stdout,
        out.stderr
    );
    let held = quarantined_tree(&sb);
    let seam = "ws-reclaim:mid-delete";
    let written = [
        ("target/irreplaceable-after-free.txt", "DO NOT LOSE ME\n"),
        ("target/debug/second-after-split.txt", "NOR ME\n"),
    ];
    for (path, body) in written {
        let out = sweep(&sb, || sb.ckpt_crash(seam, &sweep_args("0s")));
        assert!(
            out.stdout.contains(&format!("CRASH-POINT {seam}")),
            "{path}: {}{}",
            out.stdout,
            out.stderr
        );
        assert_eq!(
            get(&sb.record(&id), &["reclaim", "delete_started"]),
            &JsonValue::Bool(true)
        );
        write(&held, path, body);
    }

    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert_eq!(result(&out, "w1"), "purged", "{}{}", out.stdout, out.stderr);
    assert!(!held.exists());
    let rescued = everything_rescued(&sb, &id);
    for (path, body) in written {
        assert!(
            rescued.iter().any(|(p, b)| p == path && b == body),
            "{path} deleted unsaved: {:?}",
            rescued.iter().map(|(p, _)| p).collect::<Vec<_>>()
        );
    }
}

/// A purge whose delete stops on a file written where the freed output was
/// (`ws/changed-after-verify`, which says that running it again saves what
/// changed): running it again saves that file before deleting it.
#[test]
fn a_purge_stopped_by_a_new_file_saves_it_when_run_again() {
    if !sudo_ok("auto purge stopped by a new file") {
        return;
    }
    let (sb, _tree, id) = world("stale-auto-changed");
    let out = sweep(&sb, || sb.ckpt(&sweep_args("0s")));
    assert_eq!(
        result(&out, "w1"),
        "quarantined",
        "{}{}",
        out.stdout,
        out.stderr
    );
    let held = quarantined_tree(&sb);

    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let mut stopped = None;
    for _ in 0..20 {
        let _ = fs::remove_file(&signal);
        let mut child = sb
            .command(&sweep_args("0s"))
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env(
                "CHECKPOINT_PAUSE_AT",
                "ws-reclaim:deleting-recorded-before-delete",
            )
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn ckpt");
        let started = std::time::Instant::now();
        while !signal.exists() && child.try_wait().unwrap().is_none() {
            assert!(started.elapsed().as_secs() < 120, "the purge never paused");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let paused = signal.exists();
        if paused {
            write(&held, "target/written-during-purge.txt", "SAVE ME PLEASE\n");
            fs::write(&release, "").unwrap();
        }
        let output = child.wait_with_output().unwrap();
        let out = Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        };
        if paused || !left_alone(&out) {
            stopped = Some(out);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let out = stopped.expect("every sweep was left alone");
    assert!(
        out.stdout.contains("ws/changed-after-verify"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(held.join("target/written-during-purge.txt").exists());

    let out = sb.ckpt(&["ws", "reclaim", "w1", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!held.exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
    let rescued = everything_rescued(&sb, &id);
    assert!(
        rescued
            .iter()
            .any(|(path, body)| path == "target/written-during-purge.txt"
                && body == "SAVE ME PLEASE\n"),
        "deleted unsaved: {:?}",
        rescued.iter().map(|(p, _)| p).collect::<Vec<_>>()
    );
}
