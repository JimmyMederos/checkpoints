//! The report can outlive the Git checkout. Only a new live preview can
//! supply selection IDs, even when a cached recommendation looks current.
use super::*;
use std::os::unix::fs::{symlink, MetadataExt};

const SCAN: &[&str] = &["cleanup", "scan", "--idle", "0s"];
const STATUS: &[&str] = &["cleanup", "status"];

fn registered() -> World {
    let w = World::new();
    w.run(&["projects", "add", "."], &[0]);
    w
}
fn file(w: &World) -> PathBuf {
    w.base.join("state/ckpt/cleanup.json")
}
fn can_select(doc: &Value) -> bool {
    if get(doc, &["incomplete"]) == &false.into() {
        return true;
    }
    assert!(
        std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none(),
        "{doc:?}"
    );
    assert!(array(doc, "worktrees")
        .iter()
        .all(|r| array(r, "reasons").contains(&"stale/process-unreadable".into())));
    false
}
#[test]
fn no_cwd_fallback_or_writes_on_invalid_invocations() {
    let w = World::new();
    let before = snapshot(&w.base);
    for args in [STATUS, SCAN] {
        w.run(args, &[1]);
    }
    for args in [
        &["cleanup", "scan", "."][..],
        &["cleanup", "scan", "--yes"],
        &["cleanup", "status", "--fresh"],
        &["cleanup", "status", "--idle", "2d"],
        &["cleanup", "plan", "--fresh"],
        &["cleanup", "scan", "--archive-output"],
        &["cleanup", "--fresh", "--auto"],
        &["cleanup", "status", "--sudo-scan"],
        &["cleanup", "scan", "--idle", "never"],
    ] {
        w.run(args, &[2]);
    }
    assert_eq!(before, snapshot(&w.base));
}

#[test]
fn offline_status_is_private_and_contains_no_replayable_permissions() {
    let w = registered();
    w.drafts();
    let before = (snapshot(&w.main), snapshot(&w.tree));
    let doc = w.run(SCAN, &[0, 3]);
    assert_eq!(text(&doc, &["action"]), "scan");
    assert_eq!(int(&doc, &["inspected"]), 1);
    assert_eq!(before, (snapshot(&w.main), snapshot(&w.tree)));
    assert_eq!(fs::metadata(file(&w)).unwrap().mode() & 0o777, 0o600);
    let raw = fs::read_to_string(file(&w)).unwrap();
    for word in [
        "selection",
        "apply_argv",
        "--yes",
        "local edit",
        "ignored by Git",
    ] {
        assert!(!raw.contains(word));
    }
    fs::rename(&w.main, w.base.join("unmounted")).unwrap();
    let before = snapshot(&w.base);
    let out = Command::new(BIN)
        .current_dir(&*w.base)
        .env("PATH", "/no/git/or/systemctl")
        .env("HOME", &*w.base)
        .env("XDG_STATE_HOME", w.base.join("state"))
        .args(STATUS)
        .arg("--json")
        .output()
        .unwrap();
    let offline = checkpoint_format::parse_json_bytes(&out.stdout).unwrap();
    assert_eq!(text(&offline, &["action"]), "status");
    let canonical = |d| checkpoint_format::canonical_bytes(get(d, &["worktrees"])).unwrap();
    assert_eq!(canonical(&doc), canonical(&offline));
    assert_eq!(before, snapshot(&w.base));
}

#[test]
fn one_ranked_list_counts_each_tree_once_and_separates_gross_buckets() {
    let w = registered();
    cargo_output(&w);
    let output = w.base.join("output");
    let clean = w.base.join("clean");
    for tree in [&output, &clean] {
        git(
            &w.main,
            &["worktree", "add", "--detach", tree.to_str().unwrap()],
        );
    }
    let target = output.join("target");
    fs::create_dir(&target).unwrap();
    fs::write(
        target.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    fs::write(target.join("binary"), [1; 65536]).unwrap();
    let doc = w.run(SCAN, &[0, 3]);
    assert_eq!(array(&doc, "worktrees").len(), 3);
    if !can_select(&doc) {
        return;
    }
    for (r, (kind, key)) in array(&doc, "worktrees").iter().zip([
        ("archive", "archive_input_bytes"),
        ("output", "output_bytes"),
        ("quarantine", "after_purge_bytes"),
    ]) {
        assert_eq!(text(r, &["recommendation"]), kind, "{r:?}");
        assert_eq!(int(r, &["input_bytes"]), int(&doc, &["totals", key]));
        assert!(int(r, &["input_bytes"]) > 0);
    }
    assert!(w.tree.join("target/debug/demo").exists() && target.join("binary").exists());
    w.pristine();
}

#[test]
fn incremental_reuse_expires_on_nested_edit_git_change_lock_and_option_change() {
    let w = registered();
    let nested = w.tree.join("a/b");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("note"), "old").unwrap();
    let run = || w.run(SCAN, &[0, 3]);
    let first = run();
    if !can_select(&first) {
        return;
    }
    let checked = text(&array(&first, "worktrees")[0], &["observed_at"]);
    let same = run();
    assert_eq!(int(&same, &["reused"]), 1, "{same:?}");
    assert_eq!(
        text(&array(&same, "worktrees")[0], &["observed_at"]),
        checked
    );
    fs::write(nested.join("note"), "new").unwrap();
    assert_eq!(int(&run(), &["reused"]), 0);
    assert_eq!(int(&run(), &["reused"]), 1);
    git(&w.main, &["update-ref", "refs/remotes/origin/new", "HEAD"]);
    assert_eq!(int(&run(), &["reused"]), 0);
    assert_eq!(int(&run(), &["reused"]), 1);
    git(&w.main, &["worktree", "lock", w.tree.to_str().unwrap()]);
    let locked = run();
    assert_eq!(int(&locked, &["reused"]), 0);
    assert_eq!(
        text(&array(&locked, "worktrees")[0], &["recommendation"]),
        "keep"
    );
    git(&w.main, &["worktree", "unlock", w.tree.to_str().unwrap()]);
    run();
    assert_eq!(int(&run(), &["reused"]), 1);
    assert_eq!(
        int(
            &w.run(&["cleanup", "scan", "--fresh", "--idle", "0s"], &[0]),
            &["reused"]
        ),
        0
    );
    assert_eq!(int(&w.run(&["cleanup", "scan"], &[0]), &["reused"]), 0);
}

#[test]
fn concurrent_scan_or_corrupt_report_never_grants_permission() {
    let w = registered();
    w.run(SCAN, &[0, 3]);
    let before = fs::read(file(&w)).unwrap();
    let lock = fs::File::open(w.base.join("state/ckpt/projects.json")).unwrap();
    lock.try_lock().unwrap();
    assert_eq!(text(&w.run(SCAN, &[1]), &["code"]), "cleanup/busy");
    assert_eq!(before, fs::read(file(&w)).unwrap());
    drop(lock);
    fs::write(file(&w), r#"{"schema":1,"worktrees":[]}"#).unwrap();
    w.run(STATUS, &[1]);
    assert_eq!(int(&w.run(SCAN, &[0, 3]), &["reused"]), 0);
    fs::remove_file(file(&w)).unwrap();
    let note = w.base.join("note");
    fs::write(&note, "important").unwrap();
    symlink(&note, file(&w)).unwrap();
    w.run(SCAN, &[1]);
    w.run(STATUS, &[1]);
    w.run(&["cleanup", "scan", "--fresh"], &[1]);
    assert!(file(&w).is_symlink());
    assert_eq!(fs::read_to_string(note).unwrap(), "important");
}

#[test]
fn removing_a_registration_invalidates_status_and_disappearing_projects_are_partial() {
    let w = registered();
    let second = w.base.join("second");
    fs::create_dir(&second).unwrap();
    git(&second, &["init", "-qb", "main"]);
    w.run(SCAN, &[0, 3]);
    w.run(&["projects", "add", second.to_str().unwrap()], &[0]);
    w.run(STATUS, &[1]);
    fs::rename(&second, w.base.join("gone")).unwrap();
    let partial = w.run(SCAN, &[3]);
    assert_eq!(array(&partial, "projects").len(), 2);
    assert_eq!(array(&partial, "worktrees").len(), 1);
    w.run(STATUS, &[3]);
    w.run(&["projects", "remove", second.to_str().unwrap()], &[0]);
    w.run(STATUS, &[1]);
    w.run(SCAN, &[0, 3]);
}

#[test]
fn stale_and_future_reports_require_a_new_inspection() {
    use checkpoint_format::{canonical_bytes, parse_json_bytes, sha256_hex};
    let w = registered();
    w.run(SCAN, &[0, 3]);
    for stamp in ["2000-01-01T00:00:00.000Z", "2999-01-01T00:00:00.000Z"] {
        let mut doc = parse_json_bytes(&fs::read(file(&w)).unwrap())
            .unwrap()
            .into_object()
            .unwrap();
        doc.remove("checksum");
        doc.set("finished_at", stamp.into());
        let trees = doc.remove("worktrees").unwrap();
        let mut row = trees.as_array().unwrap()[0].clone().into_object().unwrap();
        row.set("observed_at", stamp.into());
        doc.set("worktrees", Value::Array(vec![row.into()]));
        let checksum = sha256_hex(&canonical_bytes(&doc.clone().into()).unwrap());
        doc.set("checksum", checksum.into());
        fs::write(file(&w), canonical_bytes(&doc.into()).unwrap()).unwrap();
        let status = w.run(STATUS, &[3]);
        assert_eq!(get(&status, &["stale"]), &true.into());
        let next = w.run(SCAN, &[0, 3]);
        assert_eq!(int(&next, &["reused"]), 0);
        assert_eq!(get(&next, &["stale"]), &false.into());
    }
}

#[test]
fn state_inside_a_linked_worktree_cannot_receive_a_report() {
    let w = World::new();
    symlink(&w.tree, w.base.join("state")).unwrap();
    w.run(&["projects", "add", "."], &[0]);
    let before = snapshot(&w.tree);
    let err = w.run(SCAN, &[1]);
    assert_eq!(text(&err, &["code"]), "cleanup/report-path");
    assert_eq!(before, snapshot(&w.tree));
}
