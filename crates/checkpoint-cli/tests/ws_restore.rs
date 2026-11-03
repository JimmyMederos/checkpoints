//! `ckpt ws restore`: park (reclaim) and unpark (restore), through the
//! compiled CLI on real trees (docs/HAZARDS.md H139-H143).
//!
//! Linux only, like the rest of the workspace verbs (they are refused on
//! Windows).
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "cli/ws_restore_support.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;
use support::{
    chmod, edit_record, names, project_snapshot, record_state, refused_code, staging_in, stamped,
    store_bytes, Paused,
};
use ws_sandbox::{get, git, git_available, int, json, repo, text, with_origin, write, Sandbox};

const PAUSE_INTENT: &str = "ws-restore:intent-recorded-before-staging";
const PAUSE_STAGED: &str = "ws-restore:staged-before-rename";

/// A plain workspace with everything a restore must bring back: nested
/// files, an executable, a private file, a symlink, an empty file, plus
/// ignored build output that must not come back.
fn rich_tree(sb: &Sandbox, name: &str) -> PathBuf {
    let tree = sb.tree(name);
    write(&tree, "bin/run.sh", "#!/bin/sh\necho run\n");
    chmod(&tree.join("bin/run.sh"), 0o755);
    write(&tree, "secret/key.pem", "-----BEGIN-----\n");
    chmod(&tree.join("secret/key.pem"), 0o600);
    write(&tree, "empty.txt", "");
    write(&tree, "deep/a/b/c/d.txt", "deep\n");
    std::os::unix::fs::symlink("src/lib.rs", tree.join("lib-link")).unwrap();
    std::os::unix::fs::symlink("../nowhere", tree.join("dangling")).unwrap();
    tree
}

fn restore(sb: &Sandbox, args: &[&str]) -> ws_sandbox::Out {
    let mut all = vec!["ws", "restore"];
    all.extend_from_slice(args);
    sb.ckpt(&all)
}

fn reclaim_yes(sb: &Sandbox, name: &str) {
    let out = sb.ckpt(&["ws", "reclaim", name, "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn a_reclaimed_workspace_comes_back_byte_identical_with_its_identity() {
    let sb = Sandbox::new("restore-roundtrip");
    let tree = rich_tree(&sb, "alpha");
    let id = sb.adopt(&tree);
    assert_eq!(sb.ckpt(&["ws", "save", "alpha"]).code, 0);
    // Edits after the save: the rescue writes a new checkpoint.
    write(&tree, "src/lib.rs", "pub fn a() { 42 }\n");
    write(&tree, "docs/after.md", "written after the save\n");
    let expected = project_snapshot(&tree, &["target"]);
    assert!(expected.iter().any(|(p, _)| p == "bin/run.sh"));
    assert!(expected.iter().any(|(p, _)| p == "lib-link"));
    let before = sb.record(&id);
    let old_nonce = text(&before, &["marker_nonce"]).to_string();
    sb.ckpt(&["ws", "release", "alpha"]);

    reclaim_yes(&sb, "alpha");
    assert!(!tree.exists());
    assert_eq!(record_state(&sb, &id), "reclaimed");
    assert!(stamped(&sb, &id), "the reclaim stamps its rescue");

    let out = restore(&sb, &["alpha", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["action"]), "restored");
    assert_eq!(text(&doc, &["workspace", "workspace_id"]), id);
    assert_eq!(text(&doc, &["git", "kind"]), "none");

    // Byte-identical, modes and links included; the build output is not back.
    assert_eq!(project_snapshot(&tree, &[]), expected);
    assert!(!tree.join("target").exists());
    // The same identity, a new incarnation: a fresh marker nonce, agreeing.
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "ready");
    assert_eq!(text(&record, &["path"]), tree.to_str().unwrap());
    assert_eq!(text(&record, &["name"]), "alpha");
    let nonce = text(&record, &["marker_nonce"]).to_string();
    assert_ne!(nonce, old_nonce);
    let marker = fs::read_to_string(tree.join(".checkpoint-workspace")).unwrap();
    assert!(marker.contains(&nonce) && marker.contains(&id), "{marker}");
    // Taken back: not released; the record keeps what the restore did.
    let object = record.as_object().unwrap();
    assert!(object.get("released_at").is_none());
    assert!(object.get("reclaim").is_none());
    assert_eq!(text(&record, &["restore", "phase"]), "done");
    // The head is a live save line again: GC retention no longer ages it.
    assert!(!stamped(&sb, &id));
    // Nothing of the staging is left beside it.
    assert_eq!(staging_in(&sb.ws_dir()), Vec::<String>::new());
    // It is a workspace again: listed ok, saved, and reclaimable.
    let status = sb.ckpt(&["ws", "status", tree.to_str().unwrap(), "--json"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    assert_eq!(text(&json(&status), &["saved", "state"]), "saved");
    reclaim_yes(&sb, "alpha");
    let again = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(project_snapshot(&tree, &[]), expected);
}

#[test]
fn a_restore_into_an_empty_directory_or_elsewhere_with_to_and_a_new_name() {
    let sb = Sandbox::new("restore-to");
    let tree = rich_tree(&sb, "alpha");
    let id = sb.adopt(&tree);
    let expected = project_snapshot(&tree, &["target"]);
    reclaim_yes(&sb, "alpha");

    // An empty directory at the old path is replaced (rmdir, then rename).
    fs::create_dir(&tree).unwrap();
    let out = restore(&sb, &["alpha", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(text(&json(&out), &["target_state"]), "empty_dir");
    fs::remove_dir(&tree).unwrap();

    let elsewhere = sb.ws_dir().join("beta-home");
    let out = restore(
        &sb,
        &[
            "alpha",
            "--to",
            elsewhere.to_str().unwrap(),
            "--name",
            "beta",
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!tree.exists());
    assert_eq!(project_snapshot(&elsewhere, &[]), expected);
    let record = sb.record(&id);
    assert_eq!(text(&record, &["path"]), elsewhere.to_str().unwrap());
    assert_eq!(text(&record, &["name"]), "beta");
}

#[test]
fn a_target_that_exists_is_never_written_into() {
    let sb = Sandbox::new("restore-exists");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");

    // A non-empty directory, a file, a symlink: each refused, untouched.
    for setup in ["dir", "file", "link"] {
        match setup {
            "dir" => write(&tree, "mine.txt", "someone else's\n"),
            "file" => fs::write(&tree, "a file\n").unwrap(),
            _ => std::os::unix::fs::symlink(sb.ws_dir(), &tree).unwrap(),
        }
        let before = store_bytes(&sb);
        let out = restore(&sb, &["alpha", "--yes"]);
        assert_eq!(out.code, 1, "{setup}: {}{}", out.stdout, out.stderr);
        assert_eq!(refused_code(&out), "ws/restore-target-exists", "{setup}");
        assert_eq!(store_bytes(&sb), before, "{setup}: the store is untouched");
        match setup {
            "dir" => {
                assert_eq!(names(&tree), ["mine.txt"]);
                fs::remove_dir_all(&tree).unwrap();
            }
            "file" => {
                assert_eq!(fs::read_to_string(&tree).unwrap(), "a file\n");
                fs::remove_file(&tree).unwrap();
            }
            _ => fs::remove_file(&tree).unwrap(),
        }
        assert_eq!(record_state(&sb, &id), "reclaimed");
        assert_eq!(staging_in(&sb.ws_dir()), Vec::<String>::new());
    }
}

#[test]
fn a_parent_that_does_not_exist_or_others_can_rename_in_is_refused() {
    let sb = Sandbox::new("restore-parent");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    let missing = sb.ws_dir().join("no/such/place");
    let out = restore(&sb, &["alpha", "--to", missing.to_str().unwrap(), "--yes"]);
    assert_eq!(refused_code(&out), "ws/restore-no-parent", "{}", out.stderr);
    assert!(!sb.ws_dir().join("no").exists(), "no parent is created");

    let open = sb.0.join("open");
    fs::create_dir(&open).unwrap();
    chmod(&open, 0o777);
    let out = restore(
        &sb,
        &["alpha", "--to", open.join("a").to_str().unwrap(), "--yes"],
    );
    assert_eq!(
        refused_code(&out),
        "ws/restore-parent-unsafe",
        "{}",
        out.stderr
    );
    // Sticky (like /tmp): others cannot rename what is ours.
    chmod(&open, 0o1777);
    let out = restore(
        &sb,
        &[
            "alpha",
            "--to",
            open.join("a").to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn a_restore_inside_or_over_another_workspace_is_refused() {
    let sb = Sandbox::new("restore-overlap");
    let alpha = sb.tree("alpha");
    let beta = sb.tree("beta");
    sb.adopt(&alpha);
    sb.adopt(&beta);
    reclaim_yes(&sb, "alpha");
    let inside = beta.join("sub");
    let out = restore(&sb, &["alpha", "--to", inside.to_str().unwrap(), "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-inside-workspace",
        "{}",
        out.stderr
    );
    assert!(!inside.exists());

    // A workspace whose tree is gone but whose record still holds the path
    // (here: beta deleted by hand) keeps it.
    fs::remove_dir_all(&beta).unwrap();
    let out = restore(&sb, &["alpha", "--to", beta.to_str().unwrap(), "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-path-claimed",
        "{}",
        out.stderr
    );
    assert!(!beta.exists());
    // And the store is never a target.
    let out = restore(
        &sb,
        &[
            "alpha",
            "--to",
            sb.store().join("x").to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(
        refused_code(&out),
        "ws/restore-inside-store",
        "{}",
        out.stderr
    );
}

#[test]
fn a_name_taken_since_needs_another_name() {
    let sb = Sandbox::new("restore-name");
    let alpha = sb.tree("alpha");
    let alpha_id = sb.adopt(&alpha);
    reclaim_yes(&sb, "alpha");
    let other = sb.tree("other");
    let out = sb.ckpt(&["ws", "adopt", other.to_str().unwrap(), "--name", "alpha"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let out = restore(&sb, &[&alpha_id, "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-name-taken",
        "{}",
        out.stderr
    );
    let out = restore(&sb, &[&alpha_id, "--name", "alpha-2", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn a_quarantined_or_held_workspace_is_pointed_at_move_back() {
    let sb = Sandbox::new("restore-quarantine");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    // The states a stale reclaim leaves (its real path needs sudo; see
    // `ws_stale_lifecycle.rs` and the purge test below).
    for state in ["quarantined", "held"] {
        edit_record(&sb, &id, |r| {
            r.set("state", JsonValue::from(state));
        });
        let out = restore(&sb, &["alpha", "--yes"]);
        assert_eq!(out.code, 1, "{}", out.stderr);
        assert_eq!(
            refused_code(&out),
            "ws/restore-quarantined",
            "{}",
            out.stderr
        );
        assert!(out.stderr.contains("--move-back"), "{}", out.stderr);
        assert!(!tree.exists());
    }
    // An ordinary reclaim still under way is finished first.
    edit_record(&sb, &id, |r| {
        r.set("state", JsonValue::from("reclaiming"));
    });
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-reclaim-unfinished",
        "{}",
        out.stderr
    );
    // A ready workspace has nothing to restore.
    let live = sb.tree("live");
    sb.adopt(&live);
    let out = restore(&sb, &["live", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-not-reclaimed",
        "{}",
        out.stderr
    );
}

#[test]
fn a_split_rescue_is_refused() {
    let sb = Sandbox::new("restore-split");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    // The note a reclaim writes when files changed while its delete was
    // under way and a second checkpoint saved what was left.
    edit_record(&sb, &id, |r| {
        let mut reclaim = r.get("reclaim").unwrap().as_object().unwrap().clone();
        reclaim.set(
            "note",
            JsonValue::from(
                "files changed after the rescue was verified and a delete was already under \
                 way, so a second checkpoint X saved what was still in the tree then",
            ),
        );
        r.set("reclaim", JsonValue::Object(reclaim));
    });
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-split-rescue",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!tree.exists());
}

/// `<pid>:<start time>` of this test process: a live `ws run` runner.
fn own_runner() -> String {
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let rest = &stat[stat.rfind(')').unwrap() + 1..];
    let start = rest.split_whitespace().nth(19).unwrap();
    format!("{}:{start}", std::process::id())
}

#[test]
fn a_workspace_whose_session_is_live_is_not_restored_over() {
    let sb = Sandbox::new("restore-session");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    // A session whose runner (this test) is alive: in session.
    edit_record(&sb, &id, |r| {
        r.set(
            "session",
            JsonValue::Object(checkpoint_format::JsonObject::from([
                (
                    "unit",
                    JsonValue::from(format!("ckpt-ws-{id}-abcdef.scope")),
                ),
                ("started_at", JsonValue::from("2026-11-01T00:00:00.000Z")),
                ("runner", JsonValue::from(own_runner())),
                ("keep", JsonValue::Bool(false)),
            ])),
        );
    });
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/session-active",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!tree.exists());
    assert_eq!(record_state(&sb, &id), "reclaimed");
}

#[test]
fn dry_run_touches_nothing_and_the_json_documents_have_their_shape() {
    let sb = Sandbox::new("restore-dry");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    let store_before = store_bytes(&sb);
    let ws_before = names(&sb.ws_dir());

    let out = restore(&sb, &["alpha", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    for key in [
        "schema",
        "action",
        "dry_run",
        "executed",
        "verdict",
        "workspace",
        "operation",
        "resumed",
        "name",
        "head",
        "checkpoint",
        "target",
        "target_state",
        "staging_parent",
        "files",
        "bytes",
        "objects_verified",
        "bytes_verified",
        "git",
        "not_restored",
        "leftovers",
        "notes",
        "blockers",
    ] {
        get(&doc, &[key]);
    }
    assert_eq!(int(&doc, &["schema"]), 1);
    assert_eq!(text(&doc, &["action"]), "restore");
    assert_eq!(get(&doc, &["dry_run"]), &JsonValue::Bool(true));
    assert_eq!(get(&doc, &["executed"]), &JsonValue::Bool(false));
    assert_eq!(text(&doc, &["verdict"]), "ok");
    assert_eq!(text(&doc, &["target"]), tree.to_str().unwrap());
    assert_eq!(text(&doc, &["target_state"]), "absent");
    assert_eq!(text(&doc, &["git", "kind"]), "none");
    assert!(int(&doc, &["objects_verified"]) > 0);
    assert!(get(&doc, &["workspace"])
        .as_object()
        .unwrap()
        .get("marker_nonce")
        .is_none());

    // Without --yes: the same plan, refused; with neither, nothing changed.
    let out = restore(&sb, &["alpha"]);
    assert_eq!(refused_code(&out), "ws/restore-needs-yes", "{}", out.stderr);
    assert_eq!(
        store_bytes(&sb),
        store_before,
        "--dry-run and no --yes write nothing"
    );
    assert_eq!(names(&sb.ws_dir()), ws_before);
    assert!(!tree.exists());

    let out = restore(&sb, &["alpha", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    for key in [
        "schema",
        "action",
        "executed",
        "resumed",
        "workspace",
        "target",
        "checkpoint",
        "files",
        "bytes",
        "git",
        "leftovers",
        "notes",
    ] {
        get(&doc, &[key]);
    }
    assert_eq!(text(&doc, &["action"]), "restored");
    assert_eq!(get(&doc, &["executed"]), &JsonValue::Bool(true));
    assert_eq!(text(&doc, &["workspace", "state"]), "ready");
    assert_eq!(text(&doc, &["workspace", "workspace_id"]), id);
    for key in ["kind", "detail", "commands"] {
        get(&doc, &["git", key]);
    }
}

#[test]
fn a_second_restore_or_a_reclaim_while_one_runs_is_refused() {
    let sb = Sandbox::new("restore-race");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    let held = Paused::start(&sb, PAUSE_INTENT, &["ws", "restore", "alpha", "--yes"]);
    assert_eq!(record_state(&sb, &id), "restoring");
    // Another restore of it: the restore lock is held.
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-busy",
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = restore(&sb, &["alpha", "--dry-run"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-busy",
        "{}{}",
        out.stdout,
        out.stderr
    );
    // A reclaim of it, ordinary or stale: not while it is restoring.
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restoring",
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = sb.ckpt(&[
        "ws",
        "reclaim",
        "--stale",
        "--dry-run",
        "--idle",
        "0s",
        "--json",
    ]);
    assert!(
        out.stdout.contains("stale/not-ready"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    // Adopting a tree at its target: the restore owns that path.
    fs::create_dir_all(&tree).unwrap();
    let out = sb.ckpt(&["ws", "adopt", tree.to_str().unwrap()]);
    assert_eq!(
        refused_code(&out),
        "ws/restoring",
        "{}{}",
        out.stdout,
        out.stderr
    );
    fs::remove_dir(&tree).unwrap();
    // `ws run` and `ws save`: not ready.
    let out = sb.ckpt(&["ws", "save", "alpha"]);
    assert_eq!(out.code, 1, "{}", out.stderr);

    let out = held.release();
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(record_state(&sb, &id), "ready");
    assert!(tree.join("src/lib.rs").exists());
}

#[test]
fn a_target_that_appears_before_the_rename_wins_and_the_restore_backs_out() {
    let sb = Sandbox::new("restore-appears");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let expected = project_snapshot(&tree, &["target"]);
    reclaim_yes(&sb, "alpha");
    let held = Paused::start(&sb, PAUSE_STAGED, &["ws", "restore", "alpha", "--yes"]);
    // The verified tree is staged beside the target, in a private directory.
    let staging = staging_in(&sb.ws_dir());
    assert_eq!(staging.len(), 1, "{staging:?}");
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(sb.ws_dir().join(&staging[0]))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    write(&tree, "theirs.txt", "arrived while the restore waited\n");
    let out = held.release();
    assert_eq!(
        refused_code(&out),
        "ws/restore-target-appeared",
        "{}{}",
        out.stdout,
        out.stderr
    );
    // Whatever appeared is untouched; nothing of the restore is left.
    assert_eq!(names(&tree), ["theirs.txt"]);
    assert_eq!(staging_in(&sb.ws_dir()), Vec::<String>::new());
    assert_eq!(record_state(&sb, &id), "reclaimed");
    assert!(stamped(&sb, &id), "the rescue is a rescue again");
    // Once it is moved away, the restore goes ahead.
    fs::remove_dir_all(&tree).unwrap();
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(project_snapshot(&tree, &[]), expected);
}

#[test]
fn a_damaged_rescue_is_refused_before_anything_is_written() {
    let sb = Sandbox::new("restore-damaged");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    // Corrupt every loose object of the store.
    fn corrupt(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                corrupt(&path);
            } else {
                chmod(&path, 0o644);
                fs::write(&path, b"garbage").unwrap();
            }
        }
    }
    corrupt(&sb.store().join("objects"));
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_ne!(out.code, 0);
    assert_eq!(
        refused_code(&out),
        "ws/rescue-unverified",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!tree.exists());
    assert_eq!(staging_in(&sb.ws_dir()), Vec::<String>::new());
    assert_eq!(record_state(&sb, &id), "reclaimed");
}

/// The pause register law: the seams this suite arms are exactly the
/// declared `ws restore` pause slice.
#[test]
fn the_ws_restore_pause_slice_is_what_this_suite_arms() {
    assert_eq!(
        checkpoint_format::seam::WS_RESTORE_PAUSE_POINTS,
        &[PAUSE_INTENT, PAUSE_STAGED]
    );
    for point in [PAUSE_INTENT, PAUSE_STAGED] {
        assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&point));
    }
}

#[test]
fn a_staging_directory_left_inside_a_tree_stops_its_reclaim() {
    let sb = Sandbox::new("restore-aside");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    write(
        &tree,
        ".ckpt-restore-ws-0011-abcd/tree/src/x.rs",
        "fn x() {}\n",
    );
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("ws/aside-entry"), "{}", out.stdout);
    assert!(tree
        .join(".ckpt-restore-ws-0011-abcd/tree/src/x.rs")
        .exists());
}

// ---------------------------------------------------------------------
// git
// ---------------------------------------------------------------------

/// A linked worktree `wt1` on branch `feature` (pushed), with an edit, an
/// untracked note, a git-ignored `.env` that `.ckptignore` keeps (valuable,
/// so rescued) and build output.
fn linked(sb: &Sandbox) -> (PathBuf, PathBuf, String) {
    let main = repo(sb, "main");
    with_origin(sb, &main, "main");
    write(&main, ".gitignore", "target/\n.env\n");
    git(&main, &["commit", "-qam", "ignore .env"]);
    git(&main, &["push", "-q", "origin", "main"]);
    let wt = sb.ws_dir().join("wt1");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            wt.to_str().unwrap(),
        ],
    );
    write(&wt, "src/feature.rs", "pub fn feature() {}\n");
    git(&wt, &["add", "src/feature.rs"]);
    git(&wt, &["commit", "-qm", "feature"]);
    git(&wt, &["push", "-q", "origin", "feature"]);
    write(&wt, "src/main.rs", "fn main() { println!(\"edited\"); }\n");
    write(&wt, "notes/todo.md", "remember the milk\n");
    write(&wt, ".env", "TOKEN=only-here\n");
    write(&wt, "target/debug/big.bin", &"z".repeat(1000));
    let id = sb.adopt(&wt);
    (main, wt, id)
}

fn status_lines(tree: &Path) -> Vec<String> {
    let mut lines: Vec<String> = git(tree, &["status", "--porcelain"])
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

#[test]
fn a_linked_worktree_whose_branch_did_not_move_is_registered_again() {
    if !git_available() {
        eprintln!("SKIPPED: no git");
        return;
    }
    let sb = Sandbox::new("restore-linked");
    let (main, wt, id) = linked(&sb);
    let expected = project_snapshot(&wt, &["target"]);
    assert!(
        expected.iter().any(|(p, _)| p == ".env"),
        "git-ignored, still rescued"
    );
    let status_before = status_lines(&wt);
    reclaim_yes(&sb, "wt1");
    assert!(!git(&main, &["worktree", "list"]).contains("wt1"));

    let plan = restore(&sb, &["wt1", "--dry-run", "--json"]);
    assert_eq!(
        text(&json(&plan), &["git", "kind"]),
        "attach",
        "{}",
        plan.stdout
    );
    let out = restore(&sb, &["wt1", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        text(&json(&out), &["git", "kind"]),
        "attached",
        "{}",
        out.stdout
    );
    assert_eq!(project_snapshot(&wt, &["target"]), expected);
    // Registered on its branch, at the commit; git sees the same edits.
    assert!(git(&main, &["worktree", "list"]).contains("[feature]"));
    assert_eq!(
        git(&wt, &["symbolic-ref", "--short", "HEAD"]).trim(),
        "feature"
    );
    assert_eq!(status_lines(&wt), status_before);
    assert_eq!(names(&main.join(".git/worktrees")), ["wt1"]);
    assert_eq!(staging_in(&sb.ws_dir()), Vec::<String>::new());
    assert_eq!(text(&sb.record(&id), &["restore", "git"]), "attached");
    // A workspace again: it can be reclaimed again.
    reclaim_yes(&sb, "wt1");
}

#[test]
fn a_linked_worktree_whose_branch_moved_comes_back_as_files_with_the_commands() {
    if !git_available() {
        eprintln!("SKIPPED: no git");
        return;
    }
    let sb = Sandbox::new("restore-moved");
    let (main, wt, _id) = linked(&sb);
    let expected = project_snapshot(&wt, &["target"]);
    reclaim_yes(&sb, "wt1");
    // Someone moves `feature` on in the shared repository meanwhile.
    git(&main, &["branch", "-f", "feature", "main"]);
    let out = restore(&sb, &["wt1", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["git", "kind"]), "files_only");
    assert!(
        text(&doc, &["git", "detail"]).contains("moved on"),
        "{doc:?}"
    );
    let commands: Vec<&str> = get(&doc, &["git", "commands"])
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert!(commands
        .iter()
        .any(|c| c.contains("worktree add --detach --no-checkout")));
    assert!(commands.iter().any(|c| c.contains("worktree repair")));
    // Files only: no .git fabricated, the repository untouched.
    assert_eq!(project_snapshot(&wt, &["target"]), expected);
    assert!(!wt.join(".git").exists());
    assert!(!git(&main, &["worktree", "list"]).contains("wt1"));
    // The printed commands work as printed.
    for command in commands
        .iter()
        .filter(|c| !c.starts_with('#') && !c.contains("switch"))
    {
        let ran = std::process::Command::new("sh")
            .args(["-c", command])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
    }
    assert!(git(&main, &["worktree", "list"]).contains("wt1"));
    assert!(status_lines(&wt).iter().any(|l| l.contains("notes/")));
}

#[test]
fn a_standalone_clone_comes_back_as_files_and_its_git_is_never_fabricated() {
    if !git_available() {
        eprintln!("SKIPPED: no git");
        return;
    }
    let sb = Sandbox::new("restore-clone");
    let main = repo(&sb, "upstream");
    let bare = with_origin(&sb, &main, "upstream");
    let clone = sb.ws_dir().join("clone");
    git(
        &sb.ws_dir(),
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    write(&clone, "notes/todo.md", "local\n");
    sb.adopt(&clone);
    let expected = project_snapshot(&clone, &["target"]);
    reclaim_yes(&sb, "clone");
    let out = restore(&sb, &["clone", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["git", "kind"]), "files_only");
    assert!(text(&doc, &["git", "detail"]).contains("standalone clone"));
    assert!(!clone.join(".git").exists(), "no .git is made up");
    assert_eq!(project_snapshot(&clone, &["target"]), expected);
    let commands: Vec<&str> = get(&doc, &["git", "commands"])
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert!(commands
        .iter()
        .any(|c| c.contains("remote add origin") && c.contains(bare.to_str().unwrap())));
    assert!(commands.iter().any(|c| c.contains("reset -q --mixed")));
}

// ---------------------------------------------------------------------
// stale purge (needs sudo for --sudo-scan, like ws_stale_lifecycle.rs)
// ---------------------------------------------------------------------

fn sudo_ok(test: &str) -> bool {
    let ok = std::process::Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        println!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

#[test]
fn a_purged_stale_workspace_comes_back_and_a_quarantined_one_is_moved_back() {
    if !sudo_ok("a_purged_stale_workspace_comes_back") {
        return;
    }
    let sb = Sandbox::new("restore-purge");
    let tree = rich_tree(&sb, "w1");
    let id = sb.adopt(&tree);
    let expected = project_snapshot(&tree, &["target"]);
    let stale = |grace: &str| {
        sb.ckpt(&[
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
        ])
    };
    let out = stale("0s");
    assert!(
        out.code == 0 || out.code == 3,
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(record_state(&sb, &id), "quarantined", "{}", out.stdout);
    let out = restore(&sb, &["w1", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-quarantined",
        "{}",
        out.stderr
    );
    // The purge: compared with the rescue, deleted, `reclaimed`.
    let out = stale("0s");
    assert!(
        out.code == 0 || out.code == 3,
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(record_state(&sb, &id), "reclaimed", "{}", out.stdout);
    assert!(!tree.exists());
    let out = restore(&sb, &["w1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(project_snapshot(&tree, &[]), expected);
    assert_eq!(record_state(&sb, &id), "ready");
    // Not released any more: the next timer run does not take it straight
    // back (it was just written, so it is not idle either).
    assert!(sb
        .record(&id)
        .as_object()
        .unwrap()
        .get("released_at")
        .is_none());
}
