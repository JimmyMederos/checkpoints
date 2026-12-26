//! Real-process kill proofs for `ckpt ws save` and `ckpt ws reclaim`.
//!
//! Every crash seam in `checkpoint_format::seam::WS_CRASH_POINTS` is armed in
//! a child `ckpt` process (the production protocol: `CHECKPOINT_ALLOW_CRASH_POINTS=1`
//! plus `CHECKPOINT_CRASH_AT=<seam>`), which is killed at that exact boundary.
//! The parent then inspects what a cold reader would find and proves the
//! law the reclaim protocol promises: the tree is either still in place, or
//! it is in the trash area and the registry record says `reclaiming` with
//! the operation, and the next `ckpt ws reclaim --yes` finishes the job (or
//! `ckpt ws save` repairs the save), ending with the rescue restorable.
//!
//! The executed set is asserted equal to the declared slice, so a seam that
//! is declared but not killed here, or killed here but not declared, fails.
//!
//! Linux and Windows.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "ws_reclaim_crash/staged.rs"]
mod staged;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;
use ws_sandbox::{
    dirty, files_under, get, git, git_available, int, json, repo, text, with_origin, write, Out,
    Sandbox,
};

struct World {
    sb: Sandbox,
    name: &'static str,
    tree: PathBuf,
    id: String,
    /// What a restore of the rescue must bring back.
    expected: Vec<(String, String)>,
    /// A linked worktree's administrative directory in its repository.
    admin: Option<PathBuf>,
}

fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// A plain tree, saved once, then edited: so the rescue has a new
/// checkpoint to write.
fn plain_world(tag: &str) -> World {
    let sb = Sandbox::new(tag);
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    assert_eq!(sb.ckpt(&["ws", "save", "alpha"]).code, 0);
    write(&tree, "src/lib.rs", "pub fn a() { 42 }\n");
    write(&tree, "docs/new.md", "after save\n");
    World {
        sb,
        name: "alpha",
        tree,
        id,
        expected: pairs(&[
            (".ckptignore", "target/\n"),
            ("docs/new.md", "after save\n"),
            ("docs/notes.md", "uncommitted thoughts\n"),
            ("src/lib.rs", "pub fn a() { 42 }\n"),
        ]),
        admin: None,
    }
}

/// A linked git worktree with everything pushed, so reclaim needs no flag
/// and the git cleanup is the last step.
fn git_world(tag: &str) -> World {
    let sb = Sandbox::new(tag);
    let main = repo(&sb, "main");
    with_origin(&sb, &main, "main");
    let tree = sb.ws_dir().join("wt1");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            tree.to_str().unwrap(),
        ],
    );
    git(&tree, &["push", "-q", "origin", "feature"]);
    dirty(&tree);
    let id = sb.adopt(&tree);
    World {
        admin: Some(main.join(".git/worktrees/wt1")),
        sb,
        name: "wt1",
        tree,
        id,
        expected: pairs(&[
            (".ckptignore", "target/\n"),
            (".gitignore", "target/\n"),
            ("notes/todo.md", "remember the milk\n"),
            ("src/main.rs", "fn main() { println!(\"edited\"); }\n"),
        ]),
    }
}

fn count_files(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap())
                .map(|e| {
                    if e.file_type().unwrap().is_dir() {
                        count_files(&e.path())
                    } else {
                        1
                    }
                })
                .sum()
        })
        .unwrap_or(0)
}

/// What a cold reader finds.
struct Facts {
    tree: bool,
    state: String,
    phase: Option<String>,
    trash_tree: Option<PathBuf>,
    stamped: bool,
    head_tagged: bool,
    head_exists: bool,
}

fn facts(w: &World) -> Facts {
    let record = w.sb.record(&w.id);
    let reclaim = record.as_object().unwrap().get("reclaim").cloned();
    let phase = reclaim
        .as_ref()
        .and_then(|r| r.as_object())
        .and_then(|r| r.get("phase"))
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    let trash_tree = reclaim
        .as_ref()
        .and_then(|r| r.as_object())
        .and_then(|r| r.get("trash_path"))
        .and_then(JsonValue::as_str)
        .map(PathBuf::from)
        .filter(|p| p.exists());
    let head = w.sb.head(&w.id);
    Facts {
        tree: w.tree.exists(),
        state: text(&record, &["state"]).to_string(),
        phase,
        trash_tree,
        stamped: head
            .as_ref()
            .is_some_and(|h| h.as_object().unwrap().get("rescue") == Some(&JsonValue::Bool(true))),
        head_tagged: head
            .as_ref()
            .is_some_and(|h| h.as_object().unwrap().get("workspace").is_some()),
        head_exists: head.is_some(),
    }
}

/// Arm `seam`, run, and prove the child died exactly there.
fn crash(w: &World, seam: &str, args: &[&str]) -> Out {
    let out = w.sb.ckpt_crash(seam, args);
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{seam}: the child did not die at the seam\nexit {} stdout {}\nstderr {}",
        out.code,
        out.stdout,
        out.stderr
    );
    assert_ne!(out.code, 0, "{seam}: a killed child cannot exit 0");
    out
}

fn reclaim_args(w: &World) -> Vec<&'static str> {
    vec!["ws", "reclaim", w.name, "--yes", "--json"]
}

/// The next `ws reclaim --yes` finishes (or, if the record never left
/// `ready`, simply performs) the reclaim, and the rescue restores.
fn finish_reclaim(w: &World, expect_resumed: bool) -> JsonValue {
    let stamped_at = w.sb.head(&w.id).and_then(|h| {
        h.as_object()
            .unwrap()
            .get("reclaimed_at")
            .and_then(JsonValue::as_str)
            .map(str::to_string)
    });
    let out = w.sb.ckpt(&reclaim_args(w));
    assert_eq!(out.code, 0, "recovery failed: {}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(
        get(&doc, &["resumed"]),
        &JsonValue::Bool(expect_resumed),
        "resumed flag"
    );
    assert!(!w.tree.exists(), "the tree is gone");
    assert!(
        !w.sb.ws_dir().join(".ckpt-trash").exists(),
        "no trash area is left behind"
    );
    let record = w.sb.record(&w.id);
    assert_eq!(text(&record, &["state"]), "reclaimed");
    assert_eq!(text(&record, &["reclaim", "phase"]), "done");
    assert!(int(&record, &["reclaim", "bytes_freed"]) >= 250_000 || w.admin.is_some());
    assert!(int(&record, &["reclaim", "bytes_freed"]) > 0);
    let head = w.sb.head(&w.id).unwrap();
    assert_eq!(get(&head, &["rescue"]), &JsonValue::Bool(true));
    assert_eq!(text(&head, &["workspace"]), w.id);
    if let Some(before) = stamped_at {
        assert!(
            text(&head, &["reclaimed_at"]) > before.as_str(),
            "the time to bring it back starts when the tree is gone"
        );
    }
    // The rescue is whole.
    let restored = w.sb.restored(&w.id, &w.sb.0.join("restored"));
    assert_eq!(restored, w.expected);
    if let Some(admin) = &w.admin {
        assert!(!admin.exists(), "the worktree registration is removed");
    }
    doc
}

// ---- the cases -----------------------------------------------------

fn rescue_saved_unverified() {
    let w = plain_world("k-rescue-saved");
    crash(&w, "ws-reclaim:rescue-saved-unverified", &reclaim_args(&w));
    let f = facts(&w);
    assert!(f.tree && f.state == "ready" && f.phase.is_none());
    assert!(
        f.head_exists && f.head_tagged && !f.stamped,
        "saved, not yet a rescue"
    );
    assert!(f.trash_tree.is_none());
    finish_reclaim(&w, false);
}

fn rescue_verified_intent_unwritten() {
    let w = plain_world("k-verified");
    crash(
        &w,
        "ws-reclaim:rescue-verified-intent-unwritten",
        &reclaim_args(&w),
    );
    let f = facts(&w);
    assert!(f.tree && f.state == "ready" && f.phase.is_none() && !f.stamped);
    finish_reclaim(&w, false);
}

fn intent_recorded_tree_in_place() {
    let w = plain_world("k-intent");
    crash(
        &w,
        "ws-reclaim:intent-recorded-tree-in-place",
        &reclaim_args(&w),
    );
    let f = facts(&w);
    assert!(f.tree, "nothing moved yet");
    assert_eq!(f.state, "reclaiming");
    assert_eq!(f.phase.as_deref(), Some("intent"));
    assert!(f.trash_tree.is_none() && !f.stamped);
    // The registry says so, and refuses to let the path be adopted afresh.
    let list = w.sb.ckpt(&["ws", "list"]);
    assert!(list.stdout.contains("RECLAIMING"), "{}", list.stdout);
    let refused = || {
        let adopt = w.sb.ckpt(&["ws", "adopt", w.tree.to_str().unwrap()]);
        assert_eq!(adopt.code, 1);
        assert!(adopt.stderr.contains("ws/reclaiming"), "{}", adopt.stderr);
        adopt.stderr
    };
    let by_name = format!("ws reclaim {}", w.name);
    let said = refused();
    assert!(said.contains(&by_name) && said.contains("--yes"), "{said}");
    // One that `--stale` began is continued by that, or moved back: `ws
    // reclaim <name> --yes` would refuse it.
    let id = text(&w.sb.record(&w.id), &["workspace_id"]).to_string();
    let file = w.sb.store().join(format!("workspaces/{id}.json"));
    let before = std::fs::read_to_string(&file).unwrap();
    let due = r#""reclaim":{"due_at":"2026-10-22T00:00:00.000Z","#;
    std::fs::write(&file, before.replacen(r#""reclaim":{"#, due, 1)).unwrap();
    let said = refused();
    let commands: Vec<&str> = said.split('`').filter(|c| c.starts_with("ckpt ")).collect();
    assert_eq!(commands.len(), 2, "{said}");
    assert!(commands[0].contains("--stale"), "{said}");
    assert!(commands[1].contains("--move-back"), "{said}");
    std::fs::write(&file, before).unwrap();
    finish_reclaim(&w, true);
}

fn assert_in_trash_unstamped_intent(w: &World) {
    let f = facts(w);
    assert!(!f.tree, "the path is already free");
    assert_eq!(f.state, "reclaiming");
    assert_eq!(f.phase.as_deref(), Some("intent"));
    let trash = f.trash_tree.expect("the tree is in the trash area");
    assert!(trash.join("src").exists() || trash.join("notes").exists());
    assert!(!f.stamped);
    // list and a dry run report it without changing anything.
    let list = w.sb.ckpt(&["ws", "list"]);
    assert!(list.stdout.contains("RECLAIMING"), "{}", list.stdout);
    let dry = w.sb.ckpt(&["ws", "reclaim", w.name, "--dry-run", "--json"]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    let doc = json(&dry);
    assert_eq!(text(&doc, &["action"]), "resume");
    assert_eq!(text(&doc, &["location"]), "in_trash");
    assert!(trash.exists(), "a dry run deletes nothing");
    let plain = w.sb.ckpt(&["ws", "reclaim", w.name]);
    assert_eq!(plain.code, 1, "without --yes it refuses");
    assert!(
        plain.stderr.contains("ws/reclaim-needs-yes"),
        "{}",
        plain.stderr
    );
}

fn renamed_to_trash_unverified() {
    let w = plain_world("k-renamed");
    crash(
        &w,
        "ws-reclaim:renamed-to-trash-unverified",
        &reclaim_args(&w),
    );
    assert_in_trash_unstamped_intent(&w);
    finish_reclaim(&w, true);
}

fn trash_verified_rescue_unstamped() {
    let w = plain_world("k-trash-verified");
    crash(
        &w,
        "ws-reclaim:trash-verified-rescue-unstamped",
        &reclaim_args(&w),
    );
    assert_in_trash_unstamped_intent(&w);
    finish_reclaim(&w, true);
    moved_back_with_an_old_stamp();
}

/// The next run finds a commit that is nowhere else and moves the tree back:
/// the saves of a live workspace are not a rescue that `gc` closes.
fn moved_back_with_an_old_stamp() {
    let w = git_world("k-moved-back");
    let seam = "ws-reclaim:trash-verified-rescue-unstamped";
    crash(&w, seam, &reclaim_args(&w));
    w.sb.stamp_as_0_1_1(&w.id);
    assert!(!w.sb.gc_closes(&w.id, 60));
    let trash = facts(&w).trash_tree.expect("the tree is in the trash area");
    git(&trash, &["commit", "-q", "-a", "-m", "not pushed"]);
    let out = w.sb.ckpt(&reclaim_args(&w));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let f = facts(&w);
    assert!(f.tree && f.state == "ready", "{}{}", out.stdout, out.stderr);
    assert!(f.head_tagged && !w.sb.gc_closes(&w.id, 60));
}

fn deleting_recorded_nothing_deleted() {
    let w = plain_world("k-deleting");
    let total = count_files(&w.tree);
    crash(
        &w,
        "ws-reclaim:deleting-recorded-nothing-deleted",
        &reclaim_args(&w),
    );
    let f = facts(&w);
    assert!(!f.tree && f.state == "reclaiming" && !w.sb.stamped(&w.id));
    assert_eq!(f.phase.as_deref(), Some("deleting"));
    let trash = f.trash_tree.expect("still in the trash area");
    assert_eq!(count_files(&trash), total, "nothing was deleted yet");
    finish_reclaim(&w, true);
}

/// From here the tree only goes, and the run that goes on stamps the head.
fn delete_started_rescue_unstamped() {
    let w = plain_world("k-started");
    let total = count_files(&w.tree);
    crash(
        &w,
        "ws-reclaim:delete-started-rescue-unstamped",
        &reclaim_args(&w),
    );
    let f = facts(&w);
    assert!(!f.tree && f.state == "reclaiming" && !w.sb.stamped(&w.id));
    let started = ["reclaim", "delete_started"];
    assert!(get(&w.sb.record(&w.id), &started).as_bool().unwrap());
    let trash = f.trash_tree.expect("still in the trash area");
    assert_eq!(count_files(&trash), total, "nothing was deleted yet");
    finish_reclaim(&w, true);
}

fn mid_delete() {
    let w = plain_world("k-mid-delete");
    let total = count_files(&w.tree);
    crash(&w, "ws-reclaim:mid-delete", &reclaim_args(&w));
    let f = facts(&w);
    assert!(!f.tree && f.state == "reclaiming" && f.stamped);
    assert_eq!(f.phase.as_deref(), Some("deleting"));
    let trash = f
        .trash_tree
        .expect("the remainder is still in the trash area");
    let left = count_files(&trash);
    assert!(
        left < total,
        "something was deleted ({left} of {total} left)"
    );
    // The rescue was final before the first delete: it restores now.
    let early = w.sb.restored(&w.id, &w.sb.0.join("early"));
    assert_eq!(early, w.expected);
    let doc = finish_reclaim(&w, true);
    assert!(int(&doc, &["bytes_freed"]) >= 250_000);
}

fn contents_deleted_root_standing() {
    let w = plain_world("k-root-standing");
    crash(
        &w,
        "ws-reclaim:contents-deleted-root-standing",
        &reclaim_args(&w),
    );
    let f = facts(&w);
    assert!(!f.tree && f.state == "reclaiming");
    let trash = f.trash_tree.expect("the emptied root is in the trash area");
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 0);
    finish_reclaim(&w, true);
}

fn tree_gone_record_unfinished() {
    let w = plain_world("k-tree-gone");
    crash(
        &w,
        "ws-reclaim:tree-gone-record-unfinished",
        &reclaim_args(&w),
    );
    let f = facts(&w);
    assert!(!f.tree, "the tree is gone");
    assert!(f.trash_tree.is_none(), "and so is its trash entry");
    assert_eq!(f.state, "reclaiming", "but the record has not caught up");
    assert!(f.stamped);
    // list reports it rather than showing a vanished workspace.
    let list = w.sb.ckpt(&["ws", "list"]);
    assert!(list.stdout.contains("RECLAIMING"), "{}", list.stdout);
    let dry = json(&w.sb.ckpt(&["ws", "reclaim", w.name, "--dry-run", "--json"]));
    assert_eq!(text(&dry, &["location"]), "gone");
    finish_reclaim(&w, true);
}

fn vcs_cleaned_record_unfinished() {
    if !git_available() {
        return;
    }
    let w = git_world("k-vcs-cleaned");
    let admin = w.admin.clone().unwrap();
    assert!(admin.is_dir());
    crash(
        &w,
        "ws-reclaim:vcs-cleaned-record-unfinished",
        &reclaim_args(&w),
    );
    let f = facts(&w);
    assert!(!f.tree && f.trash_tree.is_none());
    assert!(
        !admin.exists(),
        "the registration was removed before the crash"
    );
    assert_eq!(f.state, "reclaiming");
    let doc = finish_reclaim(&w, true);
    assert_eq!(text(&doc, &["vcs_cleanup", "state"]), "done");
}

fn save_saved_head_untagged() {
    let sb = Sandbox::new("k-save-untagged");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let w = World {
        sb,
        name: "alpha",
        tree,
        id,
        expected: Vec::new(),
        admin: None,
    };
    crash(&w, "ws-save:saved-head-untagged", &["ws", "save", "alpha"]);
    let claim_path = w.sb.store().join("lock.json");
    let claim = checkpoint_format::parse_json_bytes(&fs::read(&claim_path).unwrap()).unwrap();
    assert_eq!(text(&claim, &["command"]), "checkpoint");
    let f = facts(&w);
    assert!(f.head_exists, "the checkpoint was saved onto the head");
    assert!(
        !f.head_tagged,
        "but the head does not yet name the workspace"
    );
    assert!(w
        .sb
        .record(&w.id)
        .as_object()
        .unwrap()
        .get("rescue_head")
        .is_none());
    let out = w.sb.ckpt(&["ws", "save", "alpha", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        text(&json(&out), &["action"]),
        "unchanged",
        "the save itself landed"
    );
    let f = facts(&w);
    assert!(f.head_tagged && !f.stamped);
    assert_eq!(text(&w.sb.record(&w.id), &["rescue_head"]), w.id);
    assert!(!claim_path.exists(), "resumed save released its claim");
}

fn save_tagged_record_unwritten() {
    let sb = Sandbox::new("k-save-unrecorded");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let w = World {
        sb,
        name: "alpha",
        tree,
        id,
        expected: Vec::new(),
        admin: None,
    };
    crash(
        &w,
        "ws-save:tagged-record-unwritten",
        &["ws", "save", "alpha"],
    );
    assert!(
        !w.sb.store().join("lock.json").exists(),
        "tagged-record seam follows checked transaction release"
    );
    let f = facts(&w);
    assert!(f.head_exists && f.head_tagged);
    let record = w.sb.record(&w.id);
    assert!(record.as_object().unwrap().get("rescue_head").is_none());
    assert_eq!(
        get(&record, &["base", "checkpoint"]),
        &JsonValue::Null,
        "the record has not heard of the save"
    );
    let out = w.sb.ckpt(&["ws", "save", "alpha", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let record = w.sb.record(&w.id);
    assert_eq!(text(&record, &["rescue_head"]), w.id);
    assert!(get(&record, &["base", "checkpoint"]).as_str().is_some());
}

/// Focused save qualification without executing the aggregate reclaim cases.
#[test]
fn workspace_save_transaction_crash_seams_resume() {
    save_saved_head_untagged();
    save_tagged_record_unwritten();
}

const CASES: &[(&str, fn())] = &[
    ("ws-save:saved-head-untagged", save_saved_head_untagged),
    (
        "ws-save:tagged-record-unwritten",
        save_tagged_record_unwritten,
    ),
    (
        "ws-reclaim:rescue-saved-unverified",
        rescue_saved_unverified,
    ),
    (
        "ws-reclaim:rescue-verified-intent-unwritten",
        rescue_verified_intent_unwritten,
    ),
    (
        "ws-reclaim:intent-recorded-tree-in-place",
        intent_recorded_tree_in_place,
    ),
    (
        "ws-reclaim:renamed-to-trash-unverified",
        renamed_to_trash_unverified,
    ),
    (
        "ws-reclaim:trash-verified-rescue-unstamped",
        trash_verified_rescue_unstamped,
    ),
    (
        "ws-reclaim:deleting-recorded-nothing-deleted",
        deleting_recorded_nothing_deleted,
    ),
    (
        "ws-reclaim:delete-started-rescue-unstamped",
        delete_started_rescue_unstamped,
    ),
    ("ws-reclaim:mid-delete", mid_delete),
    (
        "ws-reclaim:contents-deleted-root-standing",
        contents_deleted_root_standing,
    ),
    (
        "ws-reclaim:tree-gone-record-unfinished",
        tree_gone_record_unfinished,
    ),
    (
        "ws-reclaim:vcs-cleaned-record-unfinished",
        vcs_cleaned_record_unfinished,
    ),
];

/// Every declared seam is killed and recovered here, and nothing else is
/// claimed: the executed names equal `WS_CRASH_POINTS` exactly.
#[test]
fn every_ws_seam_is_killed_and_recovered() {
    let mut executed: Vec<&str> = Vec::new();
    for (seam, case) in CASES {
        eprintln!("== {seam}");
        case();
        executed.push(seam);
    }
    executed.sort_unstable();
    let mut declared: Vec<&str> = checkpoint_store::seam::WS_CRASH_POINTS.to_vec();
    declared.sort_unstable();
    assert_eq!(executed, declared);
}

/// Armed without the allow flag, a production run never stops at a seam.
#[test]
fn an_unarmed_run_completes_through_every_seam() {
    let w = plain_world("k-unarmed");
    let out = std::process::Command::new(ws_sandbox::BIN)
        .current_dir(w.sb.project())
        .args(reclaim_args(&w))
        .env("CHECKPOINT_CRASH_AT", "ws-reclaim:mid-delete")
        .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("CRASH-POINT"));
    assert!(!w.tree.exists());
    let _ = files_under(&w.sb.0);
}

/// A trash area that cannot be looked at may hold the tree: the reclaim that
/// stopped is not finished as if the tree were gone, and the sweep does not
/// take it for one that never moved it.
#[cfg(unix)]
#[test]
fn a_trash_area_that_cannot_be_looked_at_is_not_an_empty_one() {
    let w = plain_world("k-trash-unread");
    let seam = "ws-reclaim:renamed-to-trash-unverified";
    let out = w.sb.ckpt_crash(seam, &reclaim_args(&w));
    assert!(out.stdout.contains("CRASH-POINT"), "{}", out.stderr);
    let trash = w.tree.parent().unwrap().join(".ckpt-trash");
    let moved = ws_sandbox::only_entry(&trash);
    let Some(shut) = ws_sandbox::unreadable(&trash) else {
        eprintln!("SKIPPED a_trash_area_that_cannot_be_looked_at_is_not_an_empty_one: root");
        return;
    };
    let before = w.sb.record(&w.id);
    let out = w.sb.ckpt(&reclaim_args(&w));
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/cannot-tell"), "{}", out.stderr);
    assert_eq!(w.sb.record(&w.id), before);

    // The same, where it was a stale reclaim that stopped.
    let file = w.sb.store().join(format!("workspaces/{}.json", w.id));
    let ordinary = fs::read_to_string(&file).unwrap();
    let mut stale = before.as_object().unwrap().clone();
    let mut info = get(&before, &["reclaim"]).as_object().unwrap().clone();
    info.set("due_at", "2999-01-01T00:00:00.000Z".into());
    stale.set("reclaim", info.into());
    let stale = checkpoint_format::canonical_bytes(&stale.into()).unwrap();
    fs::write(&file, stale).unwrap();
    let sweep = ["ws", "reclaim", "--stale", "--dry-run", "--json"];
    let verdict = |code: i32| {
        let out = w.sb.ckpt(&sweep);
        assert_eq!(out.code, code, "{}{}", out.stdout, out.stderr);
        let row = get(&json(&out), &["workspaces"]).as_array().unwrap()[0].clone();
        let reason = get(&row, &["reasons"]).as_array().unwrap()[0].clone();
        let verdict = text(&row, &["verdict"]).to_string();
        (verdict, text(&reason, &["code"]).to_string())
    };
    let cannot_tell = ("cannot_tell".to_string(), "ws/cannot-tell".to_string());
    assert_eq!(verdict(3), cannot_tell);
    drop(shut);
    assert_eq!(verdict(0).0, "interrupted");

    fs::write(&file, ordinary).unwrap();
    assert!(moved.join("src/lib.rs").exists());
    let out = w.sb.ckpt(&reclaim_args(&w));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!moved.exists());
}
