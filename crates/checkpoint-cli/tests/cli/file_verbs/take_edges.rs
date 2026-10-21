use super::support::{initialize, run, run_paused, tree_bytes, TempDir};

#[test]
fn take_swapped_root_after_planning_refuses_without_store_or_tree_effects() {
    let temp = TempDir::new("take-root-swap");
    initialize(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let before_store = tree_bytes(&temp.0.join(".checkpoints"));
    let original = temp.0.join("original");
    let replacement = temp.0.join("work");
    let out = run_paused(
        &temp.0,
        "take:planned-before-confirm",
        &["take", "main", "--root", "./work", "--yes", "--", "one.txt"],
        || {
            std::fs::rename(&replacement, &original).unwrap();
            std::fs::create_dir(&replacement).unwrap();
            std::fs::write(replacement.join("replacement"), b"replacement\n").unwrap();
        },
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("restore/root-identity-changed"));
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before_store);
    assert_eq!(
        std::fs::read(original.join("one.txt")).unwrap(),
        b"changed\n"
    );
    assert_eq!(
        std::fs::read(replacement.join("replacement")).unwrap(),
        b"replacement\n"
    );
}

#[test]
fn take_source_tip_moved_after_planning_refuses_without_take_effects() {
    let temp = TempDir::new("take-source-race");
    initialize(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let mut after_save_store = Vec::new();
    let mut after_save_tree = Vec::new();
    let out = run_paused(
        &temp.0,
        "take:planned-before-confirm",
        &["take", "main", "--root", "./work", "--yes", "--", "one.txt"],
        || {
            let save = run(
                &temp.0,
                &[
                    "save",
                    "--files",
                    "--root",
                    "./work",
                    "--store",
                    ".checkpoints",
                ],
            );
            assert_eq!(save.code, 0, "{}", save.stderr);
            after_save_store = tree_bytes(&temp.0.join(".checkpoints"));
            after_save_tree = tree_bytes(&temp.0.join("work"));
        },
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("restore/source-tip-moved"));
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), after_save_store);
    assert_eq!(tree_bytes(&temp.0.join("work")), after_save_tree);
}
