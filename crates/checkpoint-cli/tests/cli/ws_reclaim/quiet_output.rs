//! What the everyday reclaim path prints when there is little to say: a tree
//! with nothing ignored, and the listing of finished workspaces afterwards.

use super::{get, json, text, write, Sandbox};

#[test]
fn a_tree_with_nothing_ignored_says_so_plainly() {
    let sb = Sandbox::new("reclaim-nothing-ignored");
    let tree = sb.ws_dir().join("plain");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    sb.adopt(&tree);

    let plan = sb.ckpt(&["ws", "reclaim", "plain", "--dry-run"]);
    assert_eq!(plan.code, 0, "{}", plan.stderr);
    assert!(
        plan.stdout
            .contains("nothing unsaved: no file here is ignored"),
        "{}",
        plan.stdout
    );
    assert!(!plan.stdout.contains("NOT saved"), "{}", plan.stdout);
    // The safety line is one line, names the residuals and where they are.
    let warning: Vec<&str> = plan
        .stdout
        .lines()
        .filter(|line| line.starts_with("EXPERIMENTAL"))
        .collect();
    assert_eq!(warning.len(), 1, "{}", plan.stdout);
    assert!(warning[0].contains("(H76, H101 in docs/HAZARDS.md)"));

    let done = sb.ckpt(&["ws", "reclaim", "plain", "--yes"]);
    assert_eq!(done.code, 0, "{}", done.stderr);
    assert!(
        done.stdout.contains("(none of it ignored)"),
        "{}",
        done.stdout
    );
    assert!(!done.stdout.contains("0 B of it"), "{}", done.stdout);
}

#[test]
fn finished_workspaces_are_counted_not_listed_unless_all() {
    let sb = Sandbox::new("list-finished");
    for name in ["gone-1", "gone-2", "live"] {
        let tree = sb.ws_dir().join(name);
        write(&tree, "src/lib.rs", "pub fn a() {}\n");
        sb.adopt(&tree);
    }
    for name in ["gone-1", "gone-2"] {
        assert_eq!(sb.ckpt(&["ws", "reclaim", name, "--yes"]).code, 0);
    }

    let short = sb.ckpt(&["ws", "list"]);
    assert_eq!(short.code, 0, "{}", short.stderr);
    assert!(short.stdout.starts_with("3 workspace(s) registered"));
    assert!(short.stdout.contains("live"), "{}", short.stdout);
    assert!(!short.stdout.contains("gone-"), "{}", short.stdout);
    assert!(!short.stdout.contains("RECLAIMED"), "{}", short.stdout);
    assert!(
        short.stdout.lines().last().unwrap()
            == "2 finished workspace(s) (reclaimed, recycled or removed) hidden; --all shows them",
        "{}",
        short.stdout
    );

    let all = sb.ckpt(&["ws", "list", "--all"]);
    assert_eq!(all.code, 0, "{}", all.stderr);
    assert_eq!(all.stdout.matches("RECLAIMED").count(), 2, "{}", all.stdout);
    assert!(!all.stdout.contains("hidden"), "{}", all.stdout);

    // JSON lists every record, with or without --all.
    for args in [
        &["ws", "list", "--json"][..],
        &["ws", "list", "--json", "--all"],
    ] {
        let doc = json(&sb.ckpt(args));
        let rows = get(&doc, &["workspaces"]).as_array().unwrap();
        assert_eq!(rows.len(), 3, "{args:?}");
        let reclaimed = rows
            .iter()
            .filter(|row| text(row, &["state"]) == "reclaimed")
            .count();
        assert_eq!(reclaimed, 2, "{args:?}");
    }
}
