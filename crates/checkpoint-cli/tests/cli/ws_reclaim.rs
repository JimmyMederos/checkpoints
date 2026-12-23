//! `ckpt ws save` and `ckpt ws reclaim` end to end through the compiled
//! binary: what is saved, what is refused and why, what a dry run prints and
//! promises, what a real reclaim leaves behind, and what git state it will
//! and will not delete. Crash windows are in `ws_reclaim_crash.rs`.
//!
//! Linux and Windows, whose rooted filesystem authorities are certified for
//! reclaim (macOS refuses at run time until its own is).
#![cfg(any(target_os = "linux", windows))]

use std::fs;
use std::path::Path;

use checkpoint_format::JsonValue;

use super::ws_sandbox::{
    dirty, files_under, get, git, git_available, int, json, link_dir, repo, snapshot, text,
    unreadable, with_origin, write, Sandbox,
};

#[path = "ws_reclaim/closed_heads.rs"]
mod closed_heads;
#[path = "ws_reclaim/interrupted_restore.rs"]
mod interrupted_restore;
#[path = "ws_reclaim/quiet_output.rs"]
mod quiet_output;
#[path = "ws_reclaim/store_advice.rs"]
mod store_advice;

fn blocker_codes(doc: &JsonValue) -> Vec<String> {
    get(doc, &["blockers"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| text(b, &["code"]).to_string())
        .collect()
}

fn count_files(dir: &Path) -> usize {
    fn walk(dir: &Path) -> usize {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap())
                    .map(|e| {
                        if e.file_type().unwrap().is_dir() {
                            walk(&e.path())
                        } else {
                            1
                        }
                    })
                    .sum()
            })
            .unwrap_or(0)
    }
    walk(dir)
}

fn names(files: &[(String, String)]) -> Vec<&str> {
    files.iter().map(|(name, _)| name.as_str()).collect()
}

// ---------------------------------------------------------------------
// ws save
// ---------------------------------------------------------------------

#[test]
fn save_captures_the_tree_onto_its_own_head_and_an_unchanged_tree_writes_nothing() {
    let sb = Sandbox::new("save");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);

    let out = sb.ckpt(&["ws", "save", "alpha", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["action"]), "saved");
    assert_eq!(text(&doc, &["head"]), id);
    // `.ckptignore`, `src/lib.rs`, `docs/notes.md`: not the marker, not target/.
    assert_eq!(int(&doc, &["files"]), 3);
    assert_eq!(int(&doc, &["bytes"]), 8 + 14 + 21);
    let first = text(&doc, &["checkpoint_id"]).to_string();

    // The registry record and the head say what was saved, and by whom.
    let record = sb.record(&id);
    assert_eq!(text(&record, &["rescue_head"]), id);
    assert_eq!(text(&record, &["base", "checkpoint"]), first);
    assert!(get(&record, &["policy_hash"]).as_str().is_some());
    assert_eq!(text(&record, &["state"]), "ready");
    let head = sb.head(&id).expect("the workspace head exists");
    assert_eq!(text(&head, &["workspace"]), id);
    assert!(
        head.as_object().unwrap().get("rescue").is_none(),
        "a live workspace's head is not a rescue"
    );

    // Marker and ignored output are not in the checkpoint.
    let restored = sb.restored(&id, &sb.0.join("restored"));
    assert_eq!(
        names(&restored),
        [".ckptignore", "docs/notes.md", "src/lib.rs"]
    );

    // Unchanged: nothing is written (no new record file, same checkpoint).
    let records = count_files(&sb.store().join("records"));
    let again = json(&sb.ckpt(&["ws", "save", &tree.display().to_string(), "--json"]));
    assert_eq!(text(&again, &["action"]), "unchanged");
    assert_eq!(text(&again, &["checkpoint_id"]), first);
    assert_eq!(count_files(&sb.store().join("records")), records);

    // One edit: a new checkpoint; base stays where the line began.
    write(&tree, "src/lib.rs", "pub fn a() { 1 }\n");
    let third = json(&sb.ckpt(&["ws", "save", &id, "--json"]));
    assert_eq!(text(&third, &["action"]), "saved");
    assert_ne!(text(&third, &["checkpoint_id"]), first);
    let record = sb.record(&id);
    assert_eq!(text(&record, &["base", "checkpoint"]), first);

    let human = sb.ckpt(&["ws", "save", "alpha"]);
    assert_eq!(human.code, 0);
    assert!(
        human.stdout.contains("nothing changed since"),
        "{}",
        human.stdout
    );
}

/// The plan says that nothing can be saved yet, not the run that has been told
/// to go on. (`ws_stale.rs` has the same of a stale run.)
#[test]
fn a_plan_says_that_the_project_was_never_saved() {
    let sb = Sandbox::bare("plan-no-head");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let before = snapshot(&tree);
    for flag in ["--dry-run", "--yes"] {
        let out = sb.ckpt(&["ws", "reclaim", "alpha", flag]);
        assert_eq!(out.code, 1, "{flag}: {}{}", out.stdout, out.stderr);
        let said = format!("{}{}", out.stdout, out.stderr);
        assert!(said.contains("ws/no-project-head"), "{flag}: {said}");
        assert!(said.contains("ckpt save"), "{flag}: {said}");
    }
    assert_eq!(snapshot(&tree), before);
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    assert!(sb.head(&id).is_none());
    let out = sb.ckpt(&["save"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn save_refuses_a_store_with_no_project_head_and_unknown_or_unready_workspaces() {
    let sb = Sandbox::bare("save-refusals");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "save", "alpha"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("ws/no-project-head"), "{}", out.stderr);

    let sb = Sandbox::new("save-unknown");
    let out = sb.ckpt(&["ws", "save", "nobody"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("ws/no-such-workspace"),
        "{}",
        out.stderr
    );
    let out = sb.ckpt(&["ws", "save"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("cli/usage"), "{}", out.stderr);

    // A tree whose marker is gone cannot be shown to be the workspace.
    let tree = sb.tree("beta");
    sb.adopt(&tree);
    fs::remove_file(tree.join(".checkpoint-workspace")).unwrap();
    let out = sb.ckpt(&["ws", "save", "beta"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("ws/marker-missing"), "{}", out.stderr);
}

// ---------------------------------------------------------------------
// ws reclaim: the plan
// ---------------------------------------------------------------------

#[test]
fn dry_run_json_names_what_is_saved_and_what_is_freed() {
    let sb = Sandbox::new("dry-run");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);

    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["action"]), "reclaim");
    assert_eq!(text(&doc, &["verdict"]), "ok");
    assert_eq!(text(&doc, &["safety", "availability"]), "experimental");
    assert_eq!(
        get(&doc, &["safety", "quiescence_verified"]),
        &JsonValue::Bool(false)
    );
    assert_eq!(
        get(&doc, &["safety", "protected_broker"]),
        &JsonValue::Bool(false)
    );
    assert!(get(&doc, &["dry_run"]) == &JsonValue::Bool(true));
    assert!(get(&doc, &["executed"]) == &JsonValue::Bool(false));
    assert_eq!(text(&doc, &["rescue", "state"]), "first_save");
    assert_eq!(text(&doc, &["head"]), id);
    // Held by the store afterwards: every non-ignored file.
    assert_eq!(int(&doc, &["saved", "files"]), 3);
    assert_eq!(int(&doc, &["saved", "bytes"]), 43);
    // Freed without rescue: the ignored build output, counted.
    assert_eq!(int(&doc, &["ignored", "files"]), 2);
    assert_eq!(int(&doc, &["ignored", "bytes"]), 250_000);
    let largest = get(&doc, &["ignored", "largest"]).as_array().unwrap();
    assert_eq!(text(&largest[0], &["path"]), "target");
    assert_eq!(int(&largest[0], &["bytes"]), 250_000);
    assert!(text(&doc, &["trash"])
        .replace('\\', "/")
        .contains("/.ckpt-trash/"));
    assert!(get(&doc, &["blockers"]).as_array().unwrap().is_empty());
    // Dry-run is repeatable and does not move the plan's numbers.
    let again = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
    assert_eq!(int(&again, &["saved", "bytes"]), 43);
}

#[test]
fn dry_run_text_leads_with_the_consequence_and_changes_nothing() {
    let sb = Sandbox::new("dry-run-text");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let record_before = fs::read(sb.store().join("workspaces").join(format!("{id}.json"))).unwrap();
    let heads_before = count_files(&sb.store().join("heads"));
    let objects_before = count_files(&sb.store().join("objects"));

    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    for want in [
        "ws reclaim plan for alpha",
        "EXPERIMENTAL: stop programs writing in the tree first",
        "(H76, H101 in docs/HAZARDS.md)",
        "the first checkpoint on head",
        "3 files, 43 B saved",
        "2 files, 244.1 KiB NOT saved (.ckptignore)",
        "ignored       target",
        "policy        ",
        "no git repository here",
        if cfg!(windows) {
            ".ckpt-trash\\"
        } else {
            ".ckpt-trash/"
        },
        "this was a dry run: nothing was written or deleted",
    ] {
        assert!(
            out.stdout.contains(want),
            "missing {want:?} in\n{}",
            out.stdout
        );
    }
    // Nothing happened: tree, record, heads, objects, trash area.
    assert!(tree.join("src/lib.rs").exists());
    assert!(tree.join("target/debug/big.bin").exists());
    assert_eq!(
        fs::read(sb.store().join("workspaces").join(format!("{id}.json"))).unwrap(),
        record_before
    );
    assert_eq!(count_files(&sb.store().join("heads")), heads_before);
    assert_eq!(count_files(&sb.store().join("objects")), objects_before);
    assert!(!sb.ws_dir().join(".ckpt-trash").exists());
}

#[test]
fn without_yes_the_plan_is_printed_and_the_run_refuses() {
    let sb = Sandbox::new("needs-yes");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "alpha"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stdout.contains("ws reclaim plan for alpha"),
        "{}",
        out.stdout
    );
    assert!(
        out.stderr.contains("REFUSED [ws/reclaim-needs-yes]"),
        "{}",
        out.stderr
    );
    assert!(tree.join("src/lib.rs").exists());
    assert!(!sb.ws_dir().join(".ckpt-trash").exists());

    let both = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--yes"]);
    assert_eq!(both.code, 2);
    assert!(both.stderr.contains("cli/usage"), "{}", both.stderr);
    // --stale without --dry-run or --yes prints its report and refuses.
    let stale = sb.ckpt(&["ws", "reclaim", "--stale"]);
    assert_ne!(stale.code, 0);
    assert!(
        stale.stderr.contains("ws/reclaim-needs-yes"),
        "{}",
        stale.stderr
    );
    assert!(sb.ckpt(&["ws", "reclaim"]).stderr.contains("cli/usage"));
    assert!(sb
        .ckpt(&["ws", "reclaim", "nobody", "--yes"])
        .stderr
        .contains("ws/no-such-workspace"));
}

// ---------------------------------------------------------------------
// ws reclaim: the act
// ---------------------------------------------------------------------

#[test]
fn reclaim_rescues_verifies_deletes_records_and_the_rescue_restores() {
    let sb = Sandbox::new("reclaim");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    if !cfg!(windows) {
        assert_eq!(sb.ckpt(&["ws", "save", "alpha"]).code, 0);
    }
    // Work after the last save: an edit and a new file the rescue must catch.
    write(&tree, "src/lib.rs", "pub fn a() { 42 }\n");
    write(&tree, "docs/new.md", "written after the last save\n");

    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["action"]), "reclaimed");
    assert!(get(&doc, &["executed"]) == &JsonValue::Bool(true));
    assert!(get(&doc, &["wrote_checkpoint"]) == &JsonValue::Bool(true));
    assert_eq!(text(&doc, &["rescue_head"]), id);
    assert_eq!(int(&doc, &["saved", "files"]), 4);
    assert_eq!(int(&doc, &["ignored_freed", "bytes"]), 250_000);
    assert!(int(&doc, &["objects_verified"]) >= 3);
    assert!(int(&doc, &["bytes_freed"]) >= 250_000);

    // The path is free, the trash is gone, nothing else was touched.
    assert!(!tree.exists());
    assert_eq!(fs::read_dir(sb.ws_dir()).unwrap().count(), 0);
    assert!(sb.project().join("README.md").exists());

    // The record keeps the rescue; the head is the workspace's rescue.
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "reclaimed");
    assert_eq!(text(&record, &["rescue_head"]), id);
    assert_eq!(text(&record, &["reclaim", "phase"]), "done");
    assert!(int(&record, &["reclaim", "bytes_freed"]) >= 250_000);
    assert!(get(&record, &["reclaim", "reclaimed_at"])
        .as_str()
        .is_some());
    let head = sb.head(&id).unwrap();
    assert!(get(&head, &["rescue"]) == &JsonValue::Bool(true));
    assert_eq!(text(&head, &["workspace"]), id);
    assert!(get(&head, &["reclaimed_at"]).as_str().is_some());

    // The rescue comes back, edits and the late file included; not the
    // ignored output and not the marker.
    let restored = sb.restored(&id, &sb.0.join("restored"));
    assert_eq!(
        restored,
        [
            (".ckptignore".to_string(), "target/\n".to_string()),
            (
                "docs/new.md".to_string(),
                "written after the last save\n".to_string()
            ),
            (
                "docs/notes.md".to_string(),
                "uncommitted thoughts\n".to_string()
            ),
            ("src/lib.rs".to_string(), "pub fn a() { 42 }\n".to_string()),
        ]
    );

    // And back into the tree's own old path, which is free again.
    let again = sb.restored(&id, &tree);
    assert_eq!(again, restored);
}

#[test]
fn a_second_reclaim_reports_the_first_and_does_nothing() {
    let sb = Sandbox::new("twice");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    assert_eq!(sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]).code, 0);
    let record = fs::read(sb.store().join("workspaces").join(format!("{id}.json"))).unwrap();
    for flags in [&["--yes"][..], &["--dry-run"][..], &[][..]] {
        let mut args = vec!["ws", "reclaim", "alpha"];
        args.extend_from_slice(flags);
        let out = sb.ckpt(&args);
        assert_eq!(out.code, 0, "{flags:?}: {}", out.stderr);
        assert!(
            out.stdout.contains("was already reclaimed"),
            "{}",
            out.stdout
        );
    }
    assert_eq!(
        fs::read(sb.store().join("workspaces").join(format!("{id}.json"))).unwrap(),
        record
    );
    let json = json(&sb.ckpt(&["ws", "reclaim", &id, "--yes", "--json"]));
    assert_eq!(text(&json, &["action"]), "already_reclaimed");
}

#[test]
fn list_shows_a_reclaimed_workspace_distinctly_with_its_rescue_and_bytes_freed() {
    let sb = Sandbox::new("list");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let other = sb.tree("beta");
    sb.adopt(&other);
    assert_eq!(sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]).code, 0);

    let doc = json(&sb.ckpt(&["ws", "list", "--json"]));
    let rows = get(&doc, &["workspaces"]).as_array().unwrap();
    let alpha = rows.iter().find(|r| text(r, &["name"]) == "alpha").unwrap();
    assert_eq!(text(alpha, &["health"]), "reclaimed");
    assert_eq!(text(alpha, &["state"]), "reclaimed");
    assert_eq!(text(alpha, &["rescue_head"]), id);
    assert!(int(alpha, &["reclaim", "bytes_freed"]) > 0);
    let beta = rows.iter().find(|r| text(r, &["name"]) == "beta").unwrap();
    assert_eq!(text(beta, &["health"]), "ok");

    let human = sb.ckpt(&["ws", "list", "--status", "--all"]);
    assert_eq!(human.code, 0, "{}", human.stderr);
    assert!(human.stdout.contains("RECLAIMED"), "{}", human.stdout);
    assert!(
        human.stdout.contains(&format!("rescue head {id}")),
        "{}",
        human.stdout
    );
    assert!(!human.stdout.contains("MISSING"), "{}", human.stdout);

    // The name is free again, and a new tree at the same path is a new
    // workspace, not the old record resurrected.
    let again = sb.tree("alpha");
    let new_id = sb.adopt(&again);
    assert_ne!(new_id, id);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
    assert_eq!(text(&doc, &["workspace", "workspace_id"]), new_id);
}

// ---------------------------------------------------------------------
// ws reclaim: refusals
// ---------------------------------------------------------------------

#[test]
fn a_tree_without_its_marker_is_refused_and_left_alone() {
    let sb = Sandbox::new("no-marker");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    fs::remove_file(tree.join(".checkpoint-workspace")).unwrap();
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("ws/marker-missing"), "{}", out.stderr);
    assert!(tree.join("src/lib.rs").exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");

    // A marker naming another workspace is a mismatch.
    let other = sb.tree("beta");
    sb.adopt(&other);
    fs::copy(
        other.join(".checkpoint-workspace"),
        tree.join(".checkpoint-workspace"),
    )
    .unwrap();
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("ws/marker-mismatch"), "{}", out.stderr);
    assert!(tree.join("src/lib.rs").exists());
}

#[test]
fn an_unreadable_path_is_cannot_tell_and_nothing_is_deleted() {
    let sb = Sandbox::new("cannot-tell");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    write(&tree, "locked/secret.txt", "hidden\n");
    let Some(guard) = unreadable(&tree.join("locked")) else {
        return; // running as root: permissions do not apply
    };

    let dry = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
    assert_eq!(dry.code, 3, "{}{}", dry.stdout, dry.stderr);
    let doc = json(&dry);
    assert_eq!(text(&doc, &["verdict"]), "cannot_tell");
    // Windows looks twice: who uses the tree is asked of every entry too.
    let mut codes = blocker_codes(&doc);
    codes.dedup();
    assert_eq!(codes, ["ws/cannot-tell"]);

    let real = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
    assert_eq!(real.code, 3, "{}{}", real.stdout, real.stderr);
    assert!(real.stdout.contains("CANNOT TELL"), "{}", real.stdout);
    assert!(tree.join("src/lib.rs").exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    assert!(!sb.ws_dir().join(".ckpt-trash").exists());
    drop(guard);
}

#[test]
fn a_nested_repository_a_store_inside_the_tree_and_an_inner_workspace_all_refuse() {
    let sb = Sandbox::new("structural");

    // A nested repository's history is protected metadata: never rescued.
    let tree = sb.tree("alpha");
    write(&tree, "vendor/dep/.git/HEAD", "ref: refs/heads/main\n");
    write(&tree, "vendor/dep/lib.c", "int x;\n");
    sb.adopt(&tree);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
    assert_eq!(blocker_codes(&doc), ["ws/nested-vcs"]);
    assert!(sb
        .ckpt(&["ws", "reclaim", "alpha", "--yes"])
        .stderr
        .contains("ws/nested-vcs"));
    assert!(tree.join("vendor/dep/lib.c").exists());

    // The store lives inside the project directory: reclaiming the project
    // as a workspace would delete the rescue with it.
    // `ws adopt` no longer registers the project directory (H69), but a
    // store written by an older version may hold such a record: make one by
    // hand, from a real record of another tree, so the blocker is still
    // proved on the real reclaim path.
    let stray = sb.tree("stray");
    let stray_id = sb.adopt(&stray);
    let record_file = sb
        .store()
        .join("workspaces")
        .join(format!("{stray_id}.json"));
    let record = fs::read_to_string(&record_file).unwrap();
    fs::write(
        &record_file,
        // As JSON spells them: Windows paths have escaped backslashes.
        record.replace(
            &stray.to_str().unwrap().replace('\\', "\\\\"),
            &sb.project().to_str().unwrap().replace('\\', "\\\\"),
        ),
    )
    .unwrap();
    fs::copy(
        stray.join(".checkpoint-workspace"),
        sb.project().join(".checkpoint-workspace"),
    )
    .unwrap();
    let doc = json(&sb.ckpt(&[
        "ws",
        "reclaim",
        sb.project().to_str().unwrap(),
        "--dry-run",
        "--json",
    ]));
    assert!(blocker_codes(&doc).contains(&"ws/store-inside-tree".to_string()));
    assert!(sb.store().join("store.json").exists());

    // A registered workspace inside another: reclaim the inner one first.
    let outer = sb.tree("outer");
    let inner = outer.join("inner");
    write(&inner, "a.txt", "a\n");
    sb.adopt(&outer);
    if cfg!(windows) {
        // `ws adopt` makes none there; a store can hold such records all the
        // same (`ws new --path`).
        let elsewhere = sb.tree("inner");
        let id = sb.adopt(&elsewhere);
        fs::remove_dir_all(&inner).unwrap();
        fs::rename(&elsewhere, &inner).unwrap();
        write(&inner, "a.txt", "a\n");
        let file = sb.store().join("workspaces").join(format!("{id}.json"));
        let json = |path: &Path| path.to_str().unwrap().replace('\\', "\\\\");
        let record = fs::read_to_string(&file).unwrap();
        let moved = record.replace(&json(&elsewhere), &json(&inner));
        assert_ne!(moved, record);
        fs::write(&file, moved).unwrap();
    } else {
        sb.adopt(&inner);
    }
    let doc = json(&sb.ckpt(&["ws", "reclaim", "outer", "--dry-run", "--json"]));
    assert!(
        blocker_codes(&doc).contains(&"ws/contains-workspace".to_string()),
        "{:?}",
        blocker_codes(&doc)
    );
    assert!(inner.join("a.txt").exists());
}

// ---------------------------------------------------------------------
// ws reclaim: git
// ---------------------------------------------------------------------

#[test]
fn a_linked_worktree_with_unpushed_commits_needs_keep_branch_and_leaves_no_dangling_entry() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("git-linked");
    let main = repo(&sb, "main");
    with_origin(&sb, &main, "main");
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
    write(&wt, "src/extra.rs", "// committed on the branch\n");
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "local work"]);
    dirty(&wt);
    let id = sb.adopt(&wt);
    let admin = main.join(".git/worktrees/wt1");
    assert!(admin.is_dir());

    // Unpushed commits refuse, in the plan and in the act.
    let dry = sb.ckpt(&["ws", "reclaim", "wt1", "--dry-run", "--json"]);
    assert_eq!(dry.code, 1, "{}{}", dry.stdout, dry.stderr);
    let doc = json(&dry);
    assert_eq!(blocker_codes(&doc), ["ws/unpushed-commits"]);
    assert_eq!(text(&doc, &["vcs", "layout"]), "linked_worktree");
    assert_eq!(int(&doc, &["vcs", "unpushed"]), 1);
    let refused = sb.ckpt(&["ws", "reclaim", "wt1", "--yes"]);
    assert_eq!(refused.code, 1);
    assert!(
        refused.stderr.contains("ws/unpushed-commits"),
        "{}",
        refused.stderr
    );
    assert!(wt.join("notes/todo.md").exists());

    // With --keep-branch the commits stay on the branch in the shared repo.
    let out = sb.ckpt(&["ws", "reclaim", "wt1", "--yes", "--keep-branch", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["vcs_cleanup", "kind"]), "git-worktree");
    assert_eq!(text(&doc, &["vcs_cleanup", "state"]), "done");
    assert!(!wt.exists());
    assert!(!admin.exists(), "the worktree registration is removed");
    let listing = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(!listing.contains("wt1"), "{listing}");
    assert!(git(&main, &["log", "-1", "--format=%s", "feature"]).contains("local work"));
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");

    // The uncommitted and untracked files are in the rescue.
    let restored = sb.restored(&id, &sb.0.join("restored"));
    let by_name: std::collections::BTreeMap<&str, &str> = restored
        .iter()
        .map(|(n, c)| (n.as_str(), c.as_str()))
        .collect();
    assert_eq!(by_name["notes/todo.md"], "remember the milk\n");
    assert_eq!(
        by_name["src/main.rs"],
        "fn main() { println!(\"edited\"); }\n"
    );
    assert_eq!(by_name["src/extra.rs"], "// committed on the branch\n");
    assert!(!by_name.contains_key("target/debug/big.bin"));
}

#[test]
fn a_linked_worktree_whose_commits_are_pushed_needs_no_flag() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("git-pushed");
    let main = repo(&sb, "main");
    with_origin(&sb, &main, "main");
    dirty(&main);
    git(&main, &["stash", "push", "-q"]);
    let stash = git(&main, &["stash", "list"]);
    assert_eq!(stash.lines().count(), 1);
    let wt = sb.ws_dir().join("wt1");
    let wt_arg = wt.to_str().unwrap();
    git(&main, &["worktree", "add", "-q", "-b", "feature", wt_arg]);
    write(&wt, "src/extra.rs", "// pushed\n");
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "pushed work"]);
    git(&wt, &["push", "-q", "origin", "feature"]);
    dirty(&wt);
    sb.adopt(&wt);
    let plan = sb.ckpt(&["ws", "reclaim", "wt1", "--dry-run"]);
    assert!(!plan.stdout.contains("stash entr"), "{}", plan.stdout);
    // The main repository's stash is not the worktree's: not at risk, not counted.
    let doc = json(&sb.ckpt(&["ws", "reclaim", "wt1", "--dry-run", "--json"]));
    assert_eq!(text(&doc, &["vcs", "layout"]), "linked_worktree");
    assert_eq!(int(&doc, &["vcs", "stashes"]), 0);
    let out = sb.ckpt(&["ws", "reclaim", "wt1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!wt.exists());
    assert!(git(&main, &["branch", "--list", "feature"]).contains("feature"));
}

#[test]
fn a_standalone_clone_cannot_keep_unpushed_commits_so_keep_branch_does_not_help() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("git-clone");
    let main = repo(&sb, "main");
    let bare = with_origin(&sb, &main, "main");
    let clone = sb.ws_dir().join("clone1");
    git(
        &sb.0,
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    write(&clone, "src/local.rs", "// never pushed\n");
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "unpushed"]);
    sb.adopt(&clone);

    let dry = json(&sb.ckpt(&["ws", "reclaim", "clone1", "--dry-run", "--json"]));
    assert_eq!(blocker_codes(&dry), ["ws/clone-unpushed-commits"]);
    assert_eq!(text(&dry, &["vcs", "layout"]), "standalone_clone");
    let out = sb.ckpt(&["ws", "reclaim", "clone1", "--yes", "--keep-branch"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("ws/clone-unpushed-commits"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("Push them first"), "{}", out.stderr);
    assert!(clone.join("src/local.rs").exists());
    assert!(clone.join(".git").is_dir(), "its repository is untouched");

    // Push, and the same clone reclaims, repository and all.
    git(&clone, &["push", "-q", "origin", "main"]);
    dirty(&clone);
    let out = sb.ckpt(&["ws", "reclaim", "clone1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!clone.exists());
}

#[test]
fn clone_stashes_other_worktrees_and_work_in_progress_refuse() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("git-clone-state");
    let main = repo(&sb, "main");
    let bare = with_origin(&sb, &main, "main");

    // A stash lives in the clone's own repository: lost with it.
    let stashed = sb.ws_dir().join("stashed");
    git(
        &sb.0,
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            stashed.to_str().unwrap(),
        ],
    );
    write(&stashed, "src/main.rs", "fn main() { stash me }\n");
    git(&stashed, &["stash", "push", "-q"]);
    sb.adopt(&stashed);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "stashed", "--dry-run", "--json"]));
    assert_eq!(blocker_codes(&doc), ["ws/clone-stashes"]);

    // Another worktree registered with the clone would be orphaned.
    let hub = sb.ws_dir().join("hub");
    git(
        &sb.0,
        &["clone", "-q", bare.to_str().unwrap(), hub.to_str().unwrap()],
    );
    git(
        &hub,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            sb.0.join("side").to_str().unwrap(),
        ],
    );
    sb.adopt(&hub);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "hub", "--dry-run", "--json"]));
    assert_eq!(blocker_codes(&doc), ["ws/clone-has-worktrees"]);

    // A merge in progress: its state is in the git directory.
    let merging = sb.ws_dir().join("merging");
    git(
        &sb.0,
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            merging.to_str().unwrap(),
        ],
    );
    git(&merging, &["checkout", "-q", "-b", "other"]);
    write(&merging, "src/main.rs", "fn main() { other }\n");
    git(&merging, &["commit", "-q", "-am", "other"]);
    git(&merging, &["push", "-q", "origin", "other"]);
    git(&merging, &["checkout", "-q", "main"]);
    write(&merging, "src/main.rs", "fn main() { mine }\n");
    git(&merging, &["commit", "-q", "-am", "mine"]);
    git(&merging, &["push", "-q", "origin", "main"]);
    let merge = std::process::Command::new("git")
        .arg("-C")
        .arg(&merging)
        .args(["merge", "other"])
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(!merge.status.success(), "the merge should conflict");
    sb.adopt(&merging);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "merging", "--dry-run", "--json"]));
    assert_eq!(blocker_codes(&doc), ["ws/vcs-in-progress"]);
    assert!(merging.join("src/main.rs").exists());
}

#[test]
fn a_detached_head_holding_commits_no_branch_has_refuses_even_with_keep_branch() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("git-detached");
    let main = repo(&sb, "main");
    with_origin(&sb, &main, "main");
    let wt = sb.ws_dir().join("d1");
    git(
        &main,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    write(&wt, "src/lost.rs", "// only HEAD knows this\n");
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "detached work"]);
    sb.adopt(&wt);
    let out = sb.ckpt(&["ws", "reclaim", "d1", "--yes", "--keep-branch"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("ws/detached-commits"), "{}", out.stderr);
    assert!(wt.join("src/lost.rs").exists());

    // Give the commit a branch and it is an ordinary unpushed case.
    git(&wt, &["branch", "keep-this"]);
    let out = sb.ckpt(&["ws", "reclaim", "d1", "--yes", "--keep-branch"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(git(&main, &["log", "-1", "--format=%s", "keep-this"]).contains("detached work"));
}

#[test]
fn a_locked_worktree_is_left_alone() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("git-locked");
    let main = repo(&sb, "main");
    with_origin(&sb, &main, "main");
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
    git(&main, &["worktree", "lock", wt.to_str().unwrap()]);
    sb.adopt(&wt);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "wt1", "--dry-run", "--json"]));
    assert_eq!(blocker_codes(&doc), ["ws/worktree-locked"]);
    assert!(wt.join("src/main.rs").exists());
}

#[test]
fn a_tree_that_git_cannot_place_in_a_repository_of_its_own_is_refused() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("git-subdir");
    let main = repo(&sb, "main");
    // A workspace that is a subdirectory of a repository: deleting it would
    // show as deletions in that repository's working tree.
    let sub = main.join("pkg");
    write(&main, "pkg/a.txt", "a\n");
    sb.adopt(&sub);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "pkg", "--dry-run", "--json"]));
    assert_eq!(blocker_codes(&doc), ["ws/vcs-unsupported"]);

    // Likewise a Sapling or jj tree: the tool cannot see what it would lose.
    let jj = sb.tree("jj-tree");
    fs::create_dir_all(jj.join(".jj")).unwrap();
    sb.adopt(&jj);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "jj-tree", "--dry-run", "--json"]));
    assert!(blocker_codes(&doc).contains(&"ws/vcs-unsupported".to_string()));
    assert!(files_under(&sub).iter().any(|(n, _)| n == "a.txt"));
}

/// A ref that only the worktree has goes with its registration, so what it
/// alone names refuses the reclaim, whatever is kept of the branch.
#[test]
fn a_ref_of_the_worktrees_own_holding_commits_refuses() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("git-own-ref");
    let main = repo(&sb, "main");
    with_origin(&sb, &main, "main");
    let wt = sb.ws_dir().join("r1");
    let add = ["worktree", "add", "-q", "-b", "r1", wt.to_str().unwrap()];
    git(&main, &add);
    let commit = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "only"];
    let commit = git(&wt, &commit).trim().to_string();
    git(&wt, &["update-ref", "refs/worktree/only", &commit]);
    // One that a branch holds is not in the way.
    git(&wt, &["update-ref", "refs/bisect/good-1", "HEAD"]);
    sb.adopt(&wt);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "r1", "--dry-run", "--json"]));
    assert_eq!(blocker_codes(&doc), ["ws/worktree-ref-commits"]);
    let reclaim = ["ws", "reclaim", "r1", "--yes", "--keep-branch"];
    let out = sb.ckpt(&reclaim);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("refs/worktree/only"), "{}", out.stderr);
    assert_eq!(
        git(&wt, &["rev-parse", "refs/worktree/only"]).trim(),
        commit
    );

    // What it says to run works from the project's folder too.
    let said = out.stderr.split('`').find(|c| c.starts_with("git "));
    let said = said.unwrap_or_else(|| panic!("{}", out.stderr));
    let said = said
        .replace("<name>", "keep-only")
        .replace("NAME", "keep-only");
    let mut shell = if cfg!(windows) {
        let mut shell = std::process::Command::new("powershell");
        shell.args(["-NoProfile", "-Command"]);
        shell
    } else {
        let mut shell = std::process::Command::new("sh");
        shell.arg("-c");
        shell
    };
    let ran = shell.arg(&said).current_dir(&main).status().unwrap();
    assert!(ran.success(), "{said}");
    let out = sb.ckpt(&reclaim);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(git(&main, &["rev-parse", "keep-only"]).trim(), commit);
}
