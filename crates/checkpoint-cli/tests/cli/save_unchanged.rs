//! `ckpt save` writes nothing when the tree matches the head's tip, the way
//! `git commit` refuses an empty commit; `--allow-unchanged` forces a save.

use std::path::Path;

use super::support::{json_stdout, run_cli, tempdir};

fn save(store: &str, root: &Path, extra: &[&str]) -> checkpoint_format::JsonValue {
    let root = root.display().to_string();
    let mut args = vec![
        "save", "--store", store, "--files", "--root", &root, "--json",
    ];
    args.extend_from_slice(extra);
    let outcome = run_cli(&args);
    assert_eq!(outcome.code, 0, "save: {}", outcome.stderr);
    json_stdout(&outcome, "save")
}

fn field<'a>(doc: &'a checkpoint_format::JsonValue, key: &str) -> &'a checkpoint_format::JsonValue {
    doc.as_object()
        .and_then(|object| object.get(key))
        .unwrap_or_else(|| panic!("no {key} in {doc:?}"))
}

fn record_count(store: &Path) -> usize {
    std::fs::read_dir(store.join("records"))
        .unwrap()
        .map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap().count())
        .sum()
}

#[test]
fn an_unchanged_save_writes_nothing_until_the_tree_changes() {
    let work = tempdir("save-unchanged");
    let root = work.join("proj");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    let store = work.join("store");
    let store_arg = store.display().to_string();
    let root_arg = root.display().to_string();
    let init = run_cli(&[
        "init",
        "--store",
        &store_arg,
        "--root",
        &root_arg,
        "--project",
        "p",
    ]);
    assert_eq!(init.code, 0, "init: {}", init.stderr);

    let first = save(&store_arg, &root, &[]);
    assert_eq!(field(&first, "unchanged").as_bool(), Some(false));
    let tip = field(&first, "checkpoint_id").clone();
    let journal = std::fs::read(store.join("journal.jsonl")).unwrap();

    // Same tree: the tip is answered, nothing is written.
    let again = save(&store_arg, &root, &[]);
    assert_eq!(field(&again, "unchanged").as_bool(), Some(true));
    assert_eq!(field(&again, "checkpoint_id"), &tip);
    assert_eq!(record_count(&store), 1);
    assert_eq!(std::fs::read(store.join("journal.jsonl")).unwrap(), journal);

    // Asked for: written even though nothing changed.
    let forced = save(&store_arg, &root, &["--allow-unchanged"]);
    assert_eq!(field(&forced, "unchanged").as_bool(), Some(false));
    assert_ne!(field(&forced, "checkpoint_id"), &tip);
    assert_eq!(record_count(&store), 2);

    // A content change is always saved; so is a mode-only change.
    std::fs::write(root.join("a.txt"), "two\n").unwrap();
    let changed = save(&store_arg, &root, &[]);
    assert_eq!(field(&changed, "unchanged").as_bool(), Some(false));
    assert_eq!(record_count(&store), 3);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("a.txt"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let chmodded = save(&store_arg, &root, &[]);
        assert_eq!(field(&chmodded, "unchanged").as_bool(), Some(false));
        assert_eq!(record_count(&store), 4);
    }

    // A new empty file and a deletion are changes too.
    std::fs::write(root.join("empty"), "").unwrap();
    assert_eq!(
        field(&save(&store_arg, &root, &[]), "unchanged").as_bool(),
        Some(false)
    );
    std::fs::remove_file(root.join("empty")).unwrap();
    assert_eq!(
        field(&save(&store_arg, &root, &[]), "unchanged").as_bool(),
        Some(false)
    );
    assert_eq!(
        field(&save(&store_arg, &root, &[]), "unchanged").as_bool(),
        Some(true)
    );

    let text = run_cli(&[
        "save",
        "--store",
        &store_arg,
        "--files",
        "--root",
        &root.display().to_string(),
    ]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(
        text.stdout.starts_with("nothing changed since "),
        "{}",
        text.stdout
    );
    let _ = std::fs::remove_dir_all(&work);
}
