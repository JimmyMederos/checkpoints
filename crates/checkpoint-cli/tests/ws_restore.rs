//! `ckpt ws restore`: park (reclaim) and unpark (restore), through the
//! compiled CLI on real trees (docs/HAZARDS.md H139-H143).
//!
//! What Windows does differently is in `ws_restore_windows.rs`. macOS has no
//! `ws restore`.
#![cfg(any(target_os = "linux", windows))]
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
use ws_sandbox::{
    get, git, git_available, int, json, link_dir, repo, text, unlink_dir, with_origin, write,
    Sandbox,
};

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
    // A rescue with links is refused on Windows, which saves none either.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("src/lib.rs", tree.join("lib-link")).unwrap();
        std::os::unix::fs::symlink("../nowhere", tree.join("dangling")).unwrap();
    }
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
    assert!(cfg!(windows) || expected.iter().any(|(p, _)| p == "lib-link"));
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
    // Windows replaces none.
    fs::create_dir(&tree).unwrap();
    let out = restore(&sb, &["alpha", "--dry-run", "--json"]);
    if cfg!(windows) {
        assert_eq!(refused_code(&out), "ws/restore-target-exists");
        assert!(out.stdout.contains("is an empty folder"), "{}", out.stdout);
    } else {
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert_eq!(text(&json(&out), &["target_state"]), "empty_dir");
    }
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
            _ => link_dir(&sb.ws_dir(), &tree),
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
            _ => unlink_dir(&tree),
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
    // (Windows: `ws_restore_windows.rs`, by the parent's access list.)
    if cfg!(windows) {
        return;
    }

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

/// A record from before the rescue parts were recorded: its note is the only
/// account of a split, wherever in the note it stands.
#[test]
fn a_split_rescue_is_refused() {
    let sb = Sandbox::new("restore-split");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    // The note a reclaim writes when files changed while its delete was
    // under way and a second checkpoint saved what was left, followed by a
    // later stop's own note.
    edit_record(&sb, &id, |r| {
        let mut reclaim = r.get("reclaim").unwrap().as_object().unwrap().clone();
        reclaim.remove("rescue_checkpoints");
        reclaim.set(
            "note",
            JsonValue::from(
                "the delete stopped: x; then: files changed after the rescue was verified and \
                 a delete was already under way, so a second checkpoint X saved what was still \
                 in the tree then",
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

/// Review F1: a delete stopped part way, a file written meanwhile (a second,
/// partial rescue checkpoint), then a later stop whose note replaced the
/// first: the restore still brings back the whole tree, the union of both
/// checkpoints, and the ready record keeps the reclaim's parts.
#[test]
fn a_rescue_split_over_two_checkpoints_comes_back_whole() {
    let sb = Sandbox::new("restore-split-union");
    let tree = sb.ws_dir().join("alpha");
    write(&tree, ".ckptignore", "target/\n");
    for i in 1..=60 {
        write(&tree, &format!("src/f{i}.txt"), &format!("file {i}\n"));
    }
    let id = sb.adopt(&tree);
    let expected = project_snapshot(&tree, &[]);
    let out = sb.ckpt_crash(
        "ws-reclaim:mid-delete",
        &["ws", "reclaim", "alpha", "--yes"],
    );
    assert_ne!(out.code, 0);
    let trash = fs::read_dir(sb.ws_dir().join(".ckpt-trash"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // The killed delete got this far; a writer added a file meanwhile.
    for i in 1..=40 {
        let _ = fs::remove_file(trash.join(format!("src/f{i}.txt")));
    }
    write(&trash, "late.txt", "written during the delete\n");
    let held = Paused::start(
        &sb,
        "ws-reclaim:deleting-recorded-before-delete",
        &["ws", "reclaim", "alpha", "--yes"],
    );
    write(&trash, "zz-late2.txt", "another\n");
    let out = held.release();
    assert_eq!(
        refused_code(&out),
        "ws/changed-after-verify",
        "{}{}",
        out.stdout,
        out.stderr
    );
    fs::remove_file(trash.join("zz-late2.txt")).unwrap();
    reclaim_yes(&sb, "alpha");
    assert_eq!(record_state(&sb, &id), "reclaimed");
    let parts = get(&sb.record(&id), &["reclaim", "rescue_checkpoints"])
        .as_array()
        .unwrap()
        .len();
    assert_eq!(
        parts, 2,
        "both checkpoints are recorded, not only in a note"
    );

    let plan = restore(&sb, &["alpha", "--dry-run", "--json"]);
    assert_eq!(plan.code, 0, "{}{}", plan.stdout, plan.stderr);
    assert_eq!(
        get(&json(&plan), &["checkpoints"])
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // The plan says what a union also brings back (review N2).
    assert!(
        format!("{:?}", get(&json(&plan), &["notes"])).contains("deleted (or renamed)"),
        "{}",
        plan.stdout
    );
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let got = project_snapshot(&tree, &[]);
    let paths = |rows: &[(String, support::Entry)]| -> Vec<String> {
        let mut p: Vec<String> = rows.iter().map(|(p, _)| p.clone()).collect();
        p.sort();
        p
    };
    let mut want = paths(&expected);
    want.push("late.txt".to_string());
    want.sort();
    assert_eq!(paths(&got), want, "every file, from both parts");
    assert_eq!(
        fs::read_to_string(tree.join("late.txt")).unwrap(),
        "written during the delete\n"
    );
    for (path, entry) in &got {
        if path.starts_with("src/") {
            let want = expected.iter().find(|(p, _)| p == path).unwrap();
            assert_eq!(entry, &want.1, "{path}");
        }
    }
    // The ready record keeps the reclaim it undid, parts and all.
    let parts = get(
        &sb.record(&id),
        &["restore", "from_reclaim", "rescue_checkpoints"],
    )
    .as_array()
    .unwrap()
    .len();
    assert_eq!(parts, 2);
}

/// Review F1: a rescue checkpoint that does not hold what the reclaim
/// recorded saving is not restored as if it were the whole rescue.
#[test]
fn a_rescue_that_does_not_hold_what_the_reclaim_saved_is_refused() {
    let sb = Sandbox::new("restore-mismatch");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    edit_record(&sb, &id, |r| {
        let mut reclaim = r.get("reclaim").unwrap().as_object().unwrap().clone();
        let files = reclaim.get("saved_files").unwrap().as_int().unwrap();
        reclaim.set("saved_files", JsonValue::Int(files + 1));
        r.set("reclaim", JsonValue::Object(reclaim));
    });
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-rescue-mismatch",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(out.stderr.contains("ckpt log") || out.stdout.contains("ckpt log"));
    assert!(!tree.exists());
}

/// Review N1: the reclaim's tip is the checkpoint its delete was verified
/// against; a record whose parts do not end with it is never restored from
/// the parts alone (the tip's changes would be silently left out).
#[test]
fn a_rescue_tip_missing_from_the_parts_is_refused_not_ignored() {
    let sb = Sandbox::new("restore-tip");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let saved = sb.ckpt(&["ws", "save", "alpha", "--json"]);
    let first = text(&json(&saved), &["checkpoint_id"]).to_string();
    // What the earlier part holds: with these counts the count check alone
    // cannot tell the parts from the rescue.
    let (files, bytes) = (
        int(&json(&saved), &["files"]),
        int(&json(&saved), &["bytes"]),
    );
    write(&tree, "late.txt", "only in the tip\n");
    reclaim_yes(&sb, "alpha");
    edit_record(&sb, &id, |r| {
        let mut reclaim = r.get("reclaim").unwrap().as_object().unwrap().clone();
        reclaim.set(
            "rescue_checkpoints",
            JsonValue::Array(vec![JsonValue::from(first.as_str())]),
        );
        reclaim.set("saved_files", JsonValue::Int(files));
        reclaim.set("saved_bytes", JsonValue::Int(bytes));
        r.set("reclaim", JsonValue::Object(reclaim));
    });
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-rescue-mismatch",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!tree.exists());
}

/// Review N3: a record from before the parts were listed kept its intent-time
/// counts even when its tip legitimately moved before anything was deleted:
/// more files than recorded is a caution, fewer still refuses.
#[test]
fn a_legacy_record_whose_tip_moved_is_restored_with_a_caution() {
    let sb = Sandbox::new("restore-legacy-counts");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    let legacy = |delta: i64| {
        move |r: &mut checkpoint_format::JsonObject| {
            let mut reclaim = r.get("reclaim").unwrap().as_object().unwrap().clone();
            reclaim.remove("rescue_checkpoints");
            let files = reclaim.get("saved_files").unwrap().as_int().unwrap();
            reclaim.set("saved_files", JsonValue::Int(files + delta));
            r.set("reclaim", JsonValue::Object(reclaim));
        }
    };
    edit_record(&sb, &id, legacy(1));
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-rescue-mismatch",
        "{}{}",
        out.stdout,
        out.stderr
    );
    edit_record(&sb, &id, legacy(-2));
    let out = restore(&sb, &["alpha", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(format!("{:?}", get(&json(&out), &["notes"])).contains("predates the list"));
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// Review N4: a parent directory made again at the same real path (tooling
/// that empties and recreates its worktrees directory) that is yours takes
/// the workspace back, with a note; the parent's identity carries its birth
/// time.
#[test]
fn a_parent_made_again_at_the_same_path_by_you_takes_the_workspace_back() {
    let sb = Sandbox::new("restore-recreated");
    let home = sb.0.join("worktrees");
    let tree = home.join("alpha");
    write(&tree, "a.txt", "a\n");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    let recorded = text(&sb.record(&id), &["reclaim", "parent_identity"]).to_string();
    // Windows: the volume and the file id, which counts its reuses itself.
    assert_eq!(
        recorded.split(':').count(),
        if cfg!(windows) { 2 } else { 3 },
        "with its birth time: {recorded}"
    );
    fs::remove_dir_all(&home).unwrap();
    fs::create_dir(sb.0.join("filler")).unwrap();
    fs::create_dir(&home).unwrap();
    let out = restore(&sb, &["alpha", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        format!("{:?}", get(&json(&out), &["notes"])).contains("made again since"),
        "{}",
        out.stdout
    );
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(fs::read_to_string(tree.join("a.txt")).unwrap(), "a\n");
}

/// Review F2: a directory on the recorded path replaced by a symlink (to
/// another workspace, to the store) does not carry the tree there.
#[test]
fn a_symlinked_parent_does_not_lead_a_restore_into_another_workspace_or_the_store() {
    let sb = Sandbox::new("restore-symparent");
    let beta = sb.tree("beta");
    sb.adopt(&beta);
    let other = sb.0.join("ws2");
    let alpha = other.join("alpha");
    write(&alpha, "a.txt", "a\n");
    let id = sb.adopt(&alpha);
    reclaim_yes(&sb, "alpha");
    fs::remove_dir(&other).unwrap();
    link_dir(&beta, &other);
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-parent-moved",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(
        out.stderr.contains(&format!("ckpt ws restore {id} --")) && out.stderr.contains("--to"),
        "{}",
        out.stderr
    );
    assert!(!beta.join("alpha").exists());
    // Asking for it through the link: judged where it leads.
    let out = restore(&sb, &["alpha", "--to", alpha.to_str().unwrap(), "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-inside-workspace",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!beta.join("alpha").exists());
    // Into the store.
    unlink_dir(&other);
    link_dir(&sb.store(), &other);
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-parent-moved",
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = restore(&sb, &["alpha", "--to", alpha.to_str().unwrap(), "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-inside-store",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!sb.store().join("alpha").exists());
    assert_eq!(record_state(&sb, &id), "reclaimed");
}

/// Review F6: a workspace adopted inside another comes back to its own path
/// inside that same workspace, and nowhere else inside one. (Windows adopts
/// none inside another.)
#[cfg(target_os = "linux")]
#[test]
fn a_nested_workspace_comes_back_where_it_was_and_nowhere_else_inside() {
    let sb = Sandbox::new("restore-nested");
    let outer = sb.tree("outer");
    sb.adopt(&outer);
    let inner = outer.join("inner");
    write(&inner, "i.txt", "inner\n");
    sb.adopt(&inner);
    reclaim_yes(&sb, "inner");
    let elsewhere = outer.join("elsewhere");
    let out = restore(
        &sb,
        &["inner", "--to", elsewhere.to_str().unwrap(), "--yes"],
    );
    assert_eq!(
        refused_code(&out),
        "ws/restore-inside-workspace",
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = restore(&sb, &["inner", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(fs::read_to_string(inner.join("i.txt")).unwrap(), "inner\n");
    // The outer one still refuses to be reclaimed around it.
    let out = sb.ckpt(&["ws", "reclaim", "outer", "--dry-run", "--json"]);
    assert!(
        out.stdout.contains("ws/contains-workspace"),
        "{}",
        out.stdout
    );
}

/// Review F8: a target inside a quarantined (or held) workspace's trash area
/// would be carried along by `--move-back`, or deleted by its purge.
#[test]
fn a_target_inside_a_quarantined_trees_trash_area_is_refused() {
    let sb = Sandbox::new("restore-trash");
    let alpha = sb.tree("alpha");
    sb.adopt(&alpha);
    reclaim_yes(&sb, "alpha");
    let q = sb.tree("q");
    let qid = sb.adopt(&q);
    // q as a stale reclaim leaves it: its tree moved to a trash path.
    let parked = sb.0.join("parked-q");
    fs::rename(&q, &parked).unwrap();
    edit_record(&sb, &qid, |r| {
        r.set("state", JsonValue::from("quarantined"));
        r.set(
            "reclaim",
            JsonValue::Object(checkpoint_format::JsonObject::from([
                ("op", JsonValue::from("00112233aabbccdd")),
                ("phase", JsonValue::from("quarantined")),
                ("trash_path", JsonValue::from(parked.to_str().unwrap())),
                ("started_at", JsonValue::from("2026-11-01T00:00:00.000Z")),
                ("saved_files", JsonValue::Int(1)),
                ("saved_bytes", JsonValue::Int(1)),
                ("ignored_files", JsonValue::Int(0)),
                ("ignored_bytes", JsonValue::Int(0)),
                ("due_at", JsonValue::from("2026-11-02T00:00:00.000Z")),
            ])),
        );
    });
    let inside = parked.join("alpha");
    let out = restore(&sb, &["alpha", "--to", inside.to_str().unwrap(), "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-inside-workspace",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(out.stderr.contains("trash area"), "{}", out.stderr);
    assert!(!inside.exists());
    let trashy = sb.ws_dir().join(".ckpt-trash").join("alpha");
    fs::create_dir_all(sb.ws_dir().join(".ckpt-trash")).unwrap();
    let out = restore(&sb, &["alpha", "--to", trashy.to_str().unwrap(), "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-inside-trash",
        "{}{}",
        out.stdout,
        out.stderr
    );
}

/// Review F7: a `restoring` record that lost its operation (a ckpt that
/// predates `ws restore` rewrote it) is let go of with `--abandon`, which
/// stamps its rescue again; and a tree another ckpt adopted at the target
/// is named as such, with that way out.
#[test]
fn a_restore_an_older_ckpt_interfered_with_has_a_way_out() {
    let sb = Sandbox::new("restore-compat");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    reclaim_yes(&sb, "alpha");
    let out = sb.ckpt_crash(
        "ws-restore:placed-record-unfinished",
        &["ws", "restore", "alpha", "--yes"],
    );
    assert_ne!(out.code, 0);
    // A restoring record is schema 2: older binaries refuse to rewrite it.
    assert_eq!(int(&sb.record(&id), &["schema"]), 2);
    // An older `ws adopt` of the target wrote its own marker there.
    fs::write(
        tree.join(".checkpoint-workspace"),
        "{\"marker_nonce\":\"00\",\"schema\":1,\"store\":\"x\",\"workspace_id\":\"ws-00ff00ff00ff00ff\"}\n",
    )
    .unwrap();
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-target-adopted",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(out.stderr.contains("--abandon"), "{}", out.stderr);
    // An older `ws release --undo` dropped the operation.
    edit_record(&sb, &id, |r| {
        r.remove("restore");
    });
    let out = restore(&sb, &["alpha", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-record-damaged",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(out.stderr.contains("--abandon"), "{}", out.stderr);
    assert!(!stamped(&sb, &id));
    let out = restore(&sb, &["alpha", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(record_state(&sb, &id), "reclaimed");
    assert!(stamped(&sb, &id), "the rescue ages again");
    assert_eq!(int(&sb.record(&id), &["schema"]), 1);
    // The tree is where it was; the rescue restores elsewhere.
    assert!(tree.join("src/lib.rs").exists());
    let back = sb.ws_dir().join("alpha-back");
    let out = restore(&sb, &["alpha", "--to", back.to_str().unwrap(), "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(back.join("src/lib.rs").exists());
}

/// `<pid>:<start time>` of this test process: a live `ws run` runner.
#[cfg(target_os = "linux")]
fn own_runner() -> String {
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let rest = &stat[stat.rfind(')').unwrap() + 1..];
    let start = rest.split_whitespace().nth(19).unwrap();
    format!("{}:{start}", std::process::id())
}

#[cfg(target_os = "linux")]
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
    let mode = support::mode_of(&fs::metadata(sb.ws_dir().join(&staging[0])).unwrap());
    assert!(cfg!(windows) || mode == 0o700, "{mode:o}");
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

/// The branch moved on since the reclaim: the files come back alone, and
/// since review round 8 no re-attach commands are printed (followed after
/// the owner had made the tree a worktree, they replaced its `.git`): the
/// detail says in words what git has.
#[test]
fn a_linked_worktree_whose_branch_moved_comes_back_as_files_without_git_surgery() {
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
    assert!(
        get(&doc, &["git", "commands"])
            .as_array()
            .unwrap()
            .is_empty(),
        "{doc:?}"
    );
    // Files only: no .git fabricated, the repository untouched.
    assert_eq!(project_snapshot(&wt, &["target"]), expected);
    assert!(!wt.join(".git").exists());
    assert!(!git(&main, &["worktree", "list"]).contains("wt1"));
}

/// Review F3: a rerun never redoes `read-tree` over what the owner staged;
/// a `.git` they made after a crash is theirs: refused, kept by --abandon.
#[test]
fn a_rerun_never_rewrites_an_index_the_owner_used() {
    if !git_available() {
        eprintln!("SKIPPED: no git");
        return;
    }
    let sb = Sandbox::new("restore-index");
    let (_main, wt, _id) = linked(&sb);
    reclaim_yes(&sb, "wt1");
    let out = sb.ckpt_crash(
        "ws-restore:placed-recorded",
        &["ws", "restore", "wt1", "--yes"],
    );
    assert_ne!(out.code, 0);
    write(&wt, "staged.txt", "staged after the crash\n");
    git(&wt, &["add", "staged.txt"]);
    let out = restore(&sb, &["wt1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        git(&wt, &["diff", "--cached", "--name-only"]).trim(),
        "staged.txt"
    );

    let sb = Sandbox::new("restore-own-git");
    let (_main, wt, _id) = linked(&sb);
    reclaim_yes(&sb, "wt1");
    let out = sb.ckpt_crash(
        "ws-restore:renamed-unrecorded",
        &["ws", "restore", "wt1", "--yes"],
    );
    assert_ne!(out.code, 0);
    std::fs::remove_file(wt.join(".git")).unwrap();
    git(&wt, &["init", "-q", "-b", "mine"]);
    git(&wt, &["add", "src/main.rs"]);
    let out = restore(&sb, &["wt1", "--yes"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 1, "{said}");
    assert!(said.contains("ws/restore-not-ours"), "{said}");
    assert!(said.contains("--abandon"), "{said}");
    let out = restore(&sb, &["wt1", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        git(&wt, &["diff", "--cached", "--name-only"]).trim(),
        "src/main.rs"
    );
    assert_eq!(
        git(&wt, &["symbolic-ref", "--short", "HEAD"]).trim(),
        "mine"
    );
    assert!(!wt.join(".checkpoint-workspace").exists());
}

/// Review F4: putting git back runs no clean filter (nor hook) of the
/// repository's.
#[test]
fn registering_a_worktree_again_runs_no_filter_or_hook_of_the_repository() {
    if !git_available() {
        eprintln!("SKIPPED: no git");
        return;
    }
    let sb = Sandbox::new("restore-filter");
    let (main, wt, _id) = linked(&sb);
    let ran = sb.0.join("RAN");
    // As the `sh` that runs them reads it, on Windows too.
    let ran_text = ran.display().to_string().replace('\\', "/");
    git(
        &main,
        &[
            "config",
            "filter.x.clean",
            &format!("sh -c 'echo clean >> {ran_text}; cat'"),
        ],
    );
    git(&main, &["config", "filter.x.smudge", "cat"]);
    write(&main, ".git/info/attributes", "*.rs filter=x\n");
    for hook in [
        "post-checkout",
        "post-index-change",
        "reference-transaction",
    ] {
        let path = main.join(".git/hooks").join(hook);
        write(
            &main,
            &format!(".git/hooks/{hook}"),
            &format!("#!/bin/sh\necho {hook} >> {ran_text}\n"),
        );
        chmod(&path, 0o755);
    }
    reclaim_yes(&sb, "wt1");
    let _ = fs::remove_file(&ran);
    let out = restore(&sb, &["wt1", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&json(&out), &["git", "kind"]), "attached");
    assert!(
        !ran.exists(),
        "ran: {}",
        fs::read_to_string(&ran).unwrap_or_default()
    );
    assert!(wt.join(".git").is_file());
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
    // Since review round 9 described, not scripted: the remote, no commands.
    let commands = get(&doc, &["git", "commands"]).as_array().unwrap();
    assert!(commands.is_empty(), "{doc:?}");
    let detail = text(&doc, &["git", "detail"]);
    assert!(detail.contains(bare.to_str().unwrap()), "{detail}");
    assert!(detail.contains("plain files"), "{detail}");
}

// ---------------------------------------------------------------------
// stale purge (needs sudo for --sudo-scan, like ws_stale_lifecycle.rs)
// ---------------------------------------------------------------------

fn sudo_ok(test: &str) -> bool {
    // Windows lists who uses a tree without it.
    if cfg!(windows) {
        return true;
    }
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
    // The purge's tip is the last (here the only) part, and the counts are
    // that part's (review N1).
    let reclaim = get(&sb.record(&id), &["reclaim"]).clone();
    let parts: Vec<&str> = get(&reclaim, &["rescue_checkpoints"])
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        parts.last().copied(),
        Some(text(&reclaim, &["rescue_checkpoint"]))
    );
    assert_eq!(int(&reclaim, &["saved_files"]) as usize, expected.len());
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

/// Review item 1: the fresh-tree writer held one descriptor per directory
/// for the whole build, so a workspace with more directories than the open
/// file limit could be parked and never unparked (EMFILE). Under `ulimit -n
/// 1024`, 2,100 directories come back exactly.
#[test]
fn a_tree_with_more_directories_than_open_files_comes_back() {
    let sb = Sandbox::new("restore-many-dirs");
    let tree = sb.tree("alpha");
    for i in 0..2100 {
        write(
            &tree,
            &format!("many/d{:02}/e{i:04}/f.txt", i % 30),
            &format!("{i}\n"),
        );
    }
    sb.adopt(&tree);
    let expected = project_snapshot(&tree, &["target"]);
    reclaim_yes(&sb, "alpha");
    let command = support::ckpt_command(&sb, &["ws", "restore", "alpha", "--yes", "--json"]);
    #[cfg(unix)]
    let command = support::with_fd_limit(&command, 1024);
    let mut command = command;
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project_snapshot(&tree, &[]), expected);
    assert_eq!(staging_in(&sb.ws_dir()), Vec::<String>::new());
}
