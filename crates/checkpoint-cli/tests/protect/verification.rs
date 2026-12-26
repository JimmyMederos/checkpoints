//! Checking that an up-to-date save can still be read is a separate operation.

use super::*;

const VERIFY: &[&str] = &["protect", "status", "--verify"];

fn unchecked(doc: &JsonValue, name: &str) {
    let worktree = row(doc, name);
    assert_eq!(text(worktree, &["verification"]), "not_checked");
    assert_eq!(get(worktree, &["verified_at"]), &JsonValue::Null);
}

fn verified(doc: &JsonValue, name: &str) {
    let worktree = row(doc, name);
    assert_eq!(text(worktree, &["verification"]), "verified");
    assert!(text(worktree, &["verified_at"]).ends_with('Z'));
}

#[test]
fn a_missing_pack_fails_only_the_affected_worktree_and_no_proof_is_cached() {
    let world = World::new("read-back");
    world.add("two");
    unchecked(&world.set_up(), "one");
    let seen = world.store().join("workspaces/protect.json");
    let before = fs::read(&seen).unwrap();
    let good = world.doc(VERIFY, 0);
    verified(&good, "one");
    verified(&good, "two");
    assert_eq!(fs::read(&seen).unwrap(), before);
    let pack = fs::read_dir(world.store().join("objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            let secret = b"SECRET=one\n";
            fs::read(path)
                .unwrap()
                .windows(secret.len())
                .any(|bytes| bytes == secret)
        })
        .unwrap();
    let away = world.at("away");
    fs::rename(&pack, &away).unwrap();

    let status = world.status(0);
    assert_eq!(state(&status, "one"), "protected");
    unchecked(&status, "one");
    for args in [["protect", "status"], ["protect", "--run"]] {
        let out = world.ckpt(&args);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(out.stdout.contains("2 up to date"));
        assert!(out.stdout.contains("Stored files not checked"));
        assert!(out.stdout.contains("ckpt protect status --verify"));
    }

    let after_run = fs::read(&seen).unwrap();
    let bad = world.doc(VERIFY, 1);
    assert_eq!(state(&bad, "one"), "not_protected");
    let one = row(&bad, "one");
    assert_eq!(text(one, &["verification"]), "failed");
    assert_eq!(get(one, &["verified_at"]), &JsonValue::Null);
    assert!(text(one, &["reason"]).contains("verification failed"));
    verified(&bad, "two");
    let out = world.ckpt(VERIFY);
    assert_eq!(out.code, 1);
    assert!(out.stdout.contains("verification failed"));
    assert!(out.stdout.contains("stored files verified at"));
    assert_eq!(fs::read(&seen).unwrap(), after_run);

    fs::rename(away, pack).unwrap();
    verified(&world.doc(VERIFY, 0), "one");
    unchecked(&world.status(0), "one");
    assert_eq!(fs::read(&seen).unwrap(), after_run);
}

#[test]
fn verify_is_only_for_status_and_never_certifies_a_changed_tree() {
    let world = World::new("read-back-usage");
    for args in [
        &["protect", "--verify"][..],
        &["protect", "--run", "--verify"],
    ] {
        let out = world.ckpt(args);
        assert_eq!(out.code, 2);
        assert!(out.stderr.contains("ckpt protect status [--verify]"));
    }
    assert!(!world.store().exists());
    world.set_up();
    fs::write(world.at("one/new"), "new").unwrap();
    let doc = world.doc(VERIFY, 1);
    assert_eq!(state(&doc, "one"), "not_protected");
    unchecked(&doc, "one");
}

#[test]
fn a_new_worktree_at_the_restored_path_does_not_inherit_its_identity() {
    let world = World::new("restored-replaced");
    world.set_up();
    let made = world.doc(&["ws", "new", "mine"], 0);
    let tree = PathBuf::from(text(&made, &["workspace", "path"]));
    let name = tree.file_name().unwrap().to_str().unwrap();
    world.run(0);
    let original_id = fs::read(git_dir(&tree).join("ckpt-id")).unwrap();
    world.doc(&["ws", "reclaim", "mine", "--yes", "--keep-branch"], 0);
    world.doc(&["ws", "restore", "mine", "--yes"], 0);
    let pending = world.doc(VERIFY, 1);
    unchecked(&pending, name);
    assert_eq!(
        id(&pending, name),
        text(&made, &["workspace", "workspace_id"])
    );

    let marker = fs::read(tree.join(MARKER)).unwrap();
    fs::remove_file(tree.join(MARKER)).unwrap();
    let missing = world.status(1);
    assert_eq!(
        get(row(&missing, name), &["workspace_id"]),
        &JsonValue::Null
    );
    // Hold the old inode open even on filesystems without birth times.
    let _old = fs::File::open(&tree).unwrap();
    let path = tree.to_str().unwrap();
    git(&world.app(), &["worktree", "remove", "--force", path]);
    git(&world.app(), &["worktree", "add", "--detach", path]);
    for copied in [false, true] {
        if copied {
            fs::write(tree.join(MARKER), &marker).unwrap();
        }
        let status = world.status(1);
        let replacement = row(&status, name);
        assert_eq!(get(replacement, &["workspace_id"]), &JsonValue::Null);
        assert_eq!(get(replacement, &["checkpoint"]), &JsonValue::Null);
        let why = if copied {
            "protect/restored-tree-changed"
        } else {
            "protect/not-known"
        };
        assert!(text(replacement, &["reason"]).contains(why));
        assert_eq!(id_file(&tree), None);
    }
    let refused = world.run(1);
    assert!(text(row(&refused, name), &["reason"]).contains("protect/restored-tree-changed"));
    assert_eq!(id_file(&tree), None);

    fs::remove_file(tree.join(MARKER)).unwrap();
    // A backup of the old Git administration can supply the id alone.
    let copied_id = git_dir(&tree).join("ckpt-id");
    fs::write(&copied_id, &original_id).unwrap();
    let refused = world.run(1);
    assert!(text(row(&refused, name), &["reason"]).contains("protect/restored-tree-changed"));
    assert_eq!(fs::read(&copied_id).unwrap(), original_id);
    fs::remove_file(copied_id).unwrap();
    let run = world.run(0);
    assert_ne!(id(&run, name), id(&pending, name));
}
