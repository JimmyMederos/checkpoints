use super::*;

#[test]
fn checkpoint_and_action_versions_survive_a_deleted_checkout() {
    let w = World::new();
    let path = w.tree.to_str().unwrap();
    w.run(&["projects", "add", "."], &[0]);
    fs::write(w.main.join("parser.rs"), "checkpoint").unwrap();
    w.run(&["init"], &[0]);
    w.run(&["save", "--files"], &[0]);
    fs::create_dir(w.tree.join("src")).unwrap();
    fs::write(w.tree.join("src/parser.rs"), "before").unwrap();
    let started = w.run(&["action", "start", "--root", path], &[0]);
    fs::write(w.tree.join("src/parser.rs"), "after").unwrap();
    w.run(
        &["action", "finish", text(&started, &["id"]), "--root", path],
        &[0],
    );
    git(&w.main, &["worktree", "remove", "--force", path]);
    let before = snapshot(&w.base);
    let doc = w.run(&["find", "parser.rs", "--all"], &[0]);
    assert_eq!(int(&doc, &["total"]), 3, "{doc:?}");
    let hits = array(&doc, "matches");
    let direct = w.run(
        &["find", "src/parser.rs", "--root", path, "--limit", "1"],
        &[0],
    );
    assert_eq!(int(&direct, &["total"]), 2);
    assert_eq!(array(&direct, "matches").len(), 1);
    assert_eq!(before, snapshot(&w.base));
    let old = hits
        .iter()
        .find(|r| text(r, &["source"]) == "action" && text(r, &["side"]) == "before")
        .unwrap();
    w.run(&argv(old, "recovery_argv")[1..], &[0]);
    assert_eq!(
        fs::read(w.base.join("ckpt-recovered/src/parser.rs")).unwrap(),
        b"before"
    );
    assert!(!w.tree.exists());
    let save = hits
        .iter()
        .find(|r| text(r, &["source"]) == "checkpoint")
        .unwrap();
    let mut args = argv(save, "recovery_argv");
    w.run(&args[1..], &[1]);
    assert_eq!(
        fs::read(w.base.join("ckpt-recovered/src/parser.rs")).unwrap(),
        b"before"
    );
    args[3] = "../second";
    w.run(&args[1..], &[0]);
    assert_eq!(
        fs::read(w.base.join("second/parser.rs")).unwrap(),
        b"checkpoint"
    );
    w.run(&["materialize", "main", "../wrong", "--exact-id"], &[1]);
    assert!(!w.base.join("wrong").exists());
}

#[test]
fn absence_is_read_only_and_a_broken_source_does_not_hide_the_others() {
    let w = World::new();
    let snap = snapshot(&w.base);
    assert_eq!(int(&w.run(&["find", "missing"], &[0]), &["total"]), 0);
    for args in [
        vec!["find", "../file"],
        vec!["find", "/file"],
        vec!["find", "x", "--yes"],
        vec!["find", "x", "--root", ".", "--all"],
    ] {
        w.run(&args, &[2]);
    }
    assert_eq!(snap, snapshot(&w.base));
    w.run(&["projects", "add", "."], &[0]);
    w.run(&["init"], &[0]);
    w.run(&["save", "--files"], &[0]);
    let actions = w.base.join("state/ckpt/actions");
    std::os::unix::fs::symlink(&w.tree, &actions).unwrap();
    let doc = w.run(&["find", "tracked", "--all"], &[3]);
    assert_eq!(get(&doc, &["incomplete"]), &true.into());
    assert_eq!(int(&doc, &["total"]), 1);
    assert!(array(&doc, "issues").contains(&"action_catalog".into()));
    assert!(actions.is_symlink());
}
