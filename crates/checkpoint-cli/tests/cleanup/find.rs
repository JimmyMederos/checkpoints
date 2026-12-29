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
    let first = text(old, &["pick"]);
    let new = hits
        .iter()
        .find(|r| text(r, &["source"]) == "action" && text(r, &["side"]) == "after")
        .unwrap();
    let second = text(new, &["pick"]);
    assert_ne!(first, second);
    let preview = w.run(&argv(old, "preview_argv")[1..], &[0]);
    assert_eq!(text(&preview, &["text"]), "before");
    assert_eq!(text(&preview, &["verification"]), "verified");
    let comparison = w.run(
        &[
            "find",
            "parser.rs",
            "--all",
            "--pick",
            first,
            "--against",
            second,
            "--limit",
            "1",
        ],
        &[0],
    );
    assert_eq!(get(&comparison, &["equal"]), &false.into());
    assert_eq!(text(&comparison, &["hunks_state"]), "complete");
    assert_eq!(array(&comparison, "hunks").len(), 1);
    assert_eq!(before, snapshot(&w.base));
    let one = w.base.join("only");
    let mut copy = argv(old, "preview_argv");
    copy.extend(["--into", one.to_str().unwrap()]);
    w.run(&copy[1..], &[0]);
    assert_eq!(fs::read(one.join("src/parser.rs")).unwrap(), b"before");
    assert!(!one.join("tracked").exists());
    w.run(&copy[1..], &[1]);
    assert_eq!(fs::read(one.join("src/parser.rs")).unwrap(), b"before");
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
        vec!["find", "x", "--pick", "1"],
        vec!["find", "x", "--into", "out"],
        vec!["find", "x", "--against", "a"],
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

#[test]
fn preview_is_explicit_bounded_and_copies_only_the_selected_saved_bytes() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let w = World::new();
    let original = format!("{}💾", "x".repeat(8191));
    fs::write(w.main.join("wanted"), &original).unwrap();
    fs::write(w.main.join("decoy"), &original).unwrap();
    fs::write(w.main.join("binary"), b"abc\0xyz").unwrap();
    w.run(&["init"], &[0]);
    w.run(&["save", "--files"], &[0]);
    let binary = w.run(&["find", "binary"], &[0]);
    let bin_preview = w.run(
        &argv(&array(&binary, "matches")[0], "preview_argv")[1..],
        &[0],
    );
    assert_eq!(text(&bin_preview, &["preview_state"]), "binary");
    assert_eq!(get(&bin_preview, &["text"]), &Value::Null);
    let doc = w.run(&["find", "wanted"], &[0]);
    let row = &array(&doc, "matches")[0];
    assert!(!format!("{doc:?}").contains(&"x".repeat(100)));
    let key = text(row, &["pick"]);
    let preview = w.run(&argv(row, "preview_argv")[1..], &[0]);
    assert_eq!(text(&preview, &["preview_state"]), "truncated");
    assert_eq!(text(&preview, &["text"]).len(), 8191);
    fs::write(w.main.join("wanted"), "unrelated").unwrap();
    w.run(&["save", "--files"], &[0]);
    let copy = |q: &str, id: &str, to: &Path, code: i32| {
        w.run(
            &["find", q, "--pick", id, "--into", to.to_str().unwrap()],
            &[code],
        )
    };
    let out = w.base.join("copy");
    copy("decoy", key, &out, 1);
    copy("wanted", &"a".repeat(64), &out, 1);
    copy("wanted", key, &w.main.join("new"), 1);
    copy("wanted", key, &w.base.join("state/ckpt/new"), 1);
    let other = w.base.join("link");
    symlink(&*w.base, &other).unwrap();
    copy("wanted", key, &other.join("copy"), 1);
    assert!(!out.exists());
    let receipt = copy("wanted", key, &out, 0);
    assert_eq!(text(&receipt, &["action"]), "recover_file");
    assert_eq!(
        fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::read_to_string(out.join("wanted")).unwrap(), original);
    assert!(!out.join("decoy").exists());
    assert_eq!(fs::read(w.main.join("wanted")).unwrap(), b"unrelated");
}

#[test]
fn large_files_are_verified_even_when_only_the_digests_can_be_compared() {
    let w = World::new();
    w.run(&["init"], &[0]);
    let mut bytes = vec![b'a'; 1_100_000];
    for byte in b"xy" {
        bytes[1_099_999] = *byte;
        fs::write(w.main.join("large"), &bytes).unwrap();
        w.run(&["save", "--files"], &[0]);
    }
    let doc = w.run(&["find", "large"], &[0]);
    let hits = array(&doc, "matches");
    let key = text(&hits[0], &["pick"]);
    let preview = w.run(&argv(&hits[0], "preview_argv")[1..], &[0]);
    assert_eq!(text(&preview, &["preview_state"]), "too-large");
    assert_eq!(get(&preview, &["text"]), &Value::Null);
    let diff = w.run(
        &[
            "find",
            "large",
            "--pick",
            key,
            "--against",
            text(&hits[1], &["pick"]),
        ],
        &[0],
    );
    assert_eq!(get(&diff, &["equal"]), &false.into());
    assert_eq!(text(&diff, &["hunks_state"]), "too-large");
    let hash = text(&hits[0], &["hash"]);
    let copy = w.base.join("result");
    w.run(
        &[
            "find",
            "large",
            "--pick",
            key,
            "--into",
            copy.to_str().unwrap(),
        ],
        &[0],
    );
    assert_eq!(
        checkpoint_format::sha256_hex(&fs::read(copy.join("large")).unwrap()),
        hash
    );
    let blob = w
        .main
        .join(".checkpoints/objects")
        .join(&hash[..2])
        .join(hash);
    assert!(blob.is_file());
    fs::write(blob, vec![b'c'; bytes.len()]).unwrap();
    let out = w.base.join("damaged");
    let err = w.run(
        &[
            "find",
            "large",
            "--pick",
            key,
            "--into",
            out.to_str().unwrap(),
        ],
        &[1],
    );
    assert_eq!(text(&err, &["code"]), "cas/corrupt-object");
    assert!(!out.exists());
}

#[test]
fn symlinked_state_never_accepts_a_physical_path_for_recovery() {
    let w = World::new();
    w.run(&["init"], &[0]);
    w.run(&["save", "--files"], &[0]);
    let found = w.run(&["find", "tracked"], &[0]);
    let hit = &array(&found, "matches")[0];
    let physical = w.base.join("real-state");
    fs::create_dir(&physical).unwrap();
    std::os::unix::fs::symlink(&physical, w.base.join("state")).unwrap();
    for relative in ["ckpt", "ckpt/other/recovery"] {
        let dest = physical.join(relative);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let mut args = argv(hit, "preview_argv");
        args.extend(["--into", dest.to_str().unwrap()]);
        let refused = w.run(&args[1..], &[1]);
        assert_eq!(text(&refused, &["code"]), "find/destination");
        assert!(!dest.exists());
    }
    let sibling = physical.join("elsewhere");
    let mut args = argv(hit, "preview_argv");
    args.extend(["--into", sibling.to_str().unwrap()]);
    w.run(&args[1..], &[0]);
    assert_eq!(fs::read(sibling.join("tracked")).unwrap(), b"base\n");
}
