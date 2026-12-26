//! The runs save onto the workspace's own head, and `undo` is about what a person
//! did: it moves no head off the saves of a run.

use super::*;

fn tip(world: &World, name: &str) -> String {
    let head = fs::read_to_string(world.store().join(format!("heads/{name}.json"))).unwrap();
    text(
        &checkpoint_format::parse_json(&head).unwrap(),
        &["checkpoint_id"],
    )
    .to_string()
}

fn journal(world: &World) -> String {
    fs::read_to_string(world.store().join("journal.jsonl")).unwrap()
}

/// Write `.env` of the worktree `one`, and let a run save it.
fn run_saves(world: &World, env: &str) {
    fs::write(world.at("one").join(".env"), env).unwrap();
    assert_eq!(get(&world.run(0), &["saved"]).as_int(), Some(1), "{env}");
}

/// `args`, killed at `seam`.
fn killed(world: &World, seam: &str, args: &[&str]) {
    let mut child = world.command(args);
    child.current_dir(world.app());
    child.env("CHECKPOINT_ALLOW_CRASH_POINTS", "1");
    let out = child.env("CHECKPOINT_CRASH_AT", seam).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains(&format!("CRASH-POINT {seam}")), "{said}");
}

#[test]
fn undo_takes_back_what_a_person_did_and_no_save_of_a_run() {
    let world = World::new("undo");
    let one = id(&world.set_up(), "one");
    let first = tip(&world, "main");
    fs::write(world.app().join("a.txt"), "mine\n").unwrap();
    assert_eq!(world.ckpt(&["save"]).code, 0);
    let rows = journal(&world);
    run_saves(&world, "1");
    run_saves(&world, "2");
    assert_eq!(journal(&world), rows);
    let out = world.ckpt(&["undo"]);
    assert!(out.stdout.contains("undone: checkpoint"), "{}", out.stdout);
    assert_eq!(tip(&world, "main"), first);
    assert_eq!(world.head_file(&one, ".env"), "2");

    // Not changed since: by hand it has nothing to save, and misses no row.
    let out = world.ckpt(&["ws", "save", "one"]);
    assert!(out.stdout.contains("nothing changed"), "{}", out.stdout);
    assert!(!out.stdout.contains("journal"), "{}", out.stdout);
    let before = tip(&world, &one);
    fs::write(world.at("one").join(".env"), "3").unwrap();
    assert_eq!(world.ckpt(&["ws", "save", "one"]).code, 0);
    run_saves(&world, "4");
    let newest = tip(&world, &one);
    let out = world.ckpt(&["undo"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let stays = format!("{one} has newer saves, so it stays");
    let fork = format!("`ckpt fork {} --yes`", &before[..12]);
    for said in ["not undone: ", &stays, &fork] {
        assert!(out.stdout.contains(said), "{said}: {}", out.stdout);
    }
    let redo = world.doc(&["redo"], 0);
    let kept = &get(&redo, &["receipt", "applied"]).as_array().unwrap()[0];
    assert_eq!(text(kept, &["head"]), one);
    assert_eq!(text(kept, &["action"]), "kept");
    assert_eq!(tip(&world, &one), newest);
    assert_eq!(state(&world.status(0), "one"), "protected");
    let out = world.ckpt(&["verify"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// Its row is the only thing with which `undo` finds it.
#[test]
fn a_save_by_hand_that_was_killed_gets_its_row_before_a_run_moves_the_head() {
    let world = World::new("pending");
    let one = id(&world.set_up(), "one");
    fs::write(world.at("one").join(".env"), "hand").unwrap();
    let rows = journal(&world).lines().count();
    killed(
        &world,
        "save:head-moved-journal-unwritten",
        &["ws", "save", "one"],
    );
    let by_hand = tip(&world, &one);
    assert_eq!(journal(&world).lines().count(), rows);
    run_saves(&world, "run");
    let rows_now: Vec<String> = journal(&world).lines().map(str::to_owned).collect();
    assert_eq!(rows_now.len(), rows + 1);
    assert!(rows_now[rows].contains(&by_hand), "{}", rows_now[rows]);
    let out = world.ckpt(&["undo"]);
    assert!(out.stdout.contains("newer saves"), "{}", out.stdout);
    assert_eq!(world.head_file(&one, ".env"), "run");
}

/// Whatever came between, what brings a removed worktree back is what the last run
/// saw in it, also where that was there once before.
#[test]
fn a_removed_worktree_comes_back_as_the_last_run_saw_it() {
    type Between = fn(&World, &str);
    let reclaimed: Between = |world, _| {
        let out = world.ckpt(&["ws", "adopt", world.at("one").to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        for args in [
            &["ws", "reclaim", "one", "--yes", "--keep-branch"][..],
            &["ws", "restore", "one", "--yes"],
        ] {
            let out = world.ckpt(args);
            assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        }
    };
    let by_hand: Between = |world, _| assert_eq!(world.ckpt(&["ws", "save", "one"]).code, 0);
    let cut_off: Between = |world, id| {
        killed(
            world,
            "ws-save:tagged-record-unwritten",
            &["ws", "save", "one"],
        );
        // What is saved is found on the head, whatever was not written after it.
        assert_eq!(world.head_file(id, ".env"), "2");
        let out = world.ckpt_in(&world.at("one"), &["ws", "status", "--json"]);
        assert_eq!(text(&json(&out), &["saved", "state"]), "saved");
        let row = world.status(1);
        assert_eq!(text(row_of(&row), &["checkpoint"]), tip(world, id));
    };
    let other_head: Between = |world, id| {
        let args = ["fork", "main", &format!("{id}-auto"), "--yes"];
        let out = world.ckpt(&args);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    };
    for between in [reclaimed, by_hand, cut_off, other_head] {
        let world = World::new("sequence");
        let one = id(&world.set_up(), "one");
        run_saves(&world, "1");
        fs::write(world.at("one").join(".env"), "2").unwrap();
        between(&world, &one);
        fs::write(world.at("one").join(".env"), "1").unwrap();
        assert_eq!(state(&world.run(0), "one"), "protected");
        let head = fs::read_to_string(world.store().join(format!("heads/{one}.json"))).unwrap();
        assert!(!head.contains("reclaimed_at"), "{head}");
        git(
            &world.app(),
            &[
                "worktree",
                "remove",
                "--force",
                world.at("one").to_str().unwrap(),
            ],
        );
        let done = world.run(0);
        let removed = &get(&done, &["removed"]).as_array().unwrap()[0];
        assert!(text(removed, &["recover"]).contains(&one));
        assert_eq!(world.head_file(&one, ".env"), "1");
    }
}

fn row_of(doc: &JsonValue) -> &JsonValue {
    row(doc, "one")
}

/// An app starts the tree, then hands it to ckpt. Its last edit happens
/// after the timer's last run. Both recovery paths must return that edit.
#[test]
fn a_released_external_tree_survives_cleanup_and_the_next_protection_run() {
    let world = World::new("external-roundtrip");
    let tree = world.at("one");
    git(&tree, &["checkout", "-q", "-b", "agent/topic"]);
    let base = git(&tree, &["rev-parse", "HEAD"]);
    fs::write(tree.join(".gitignore"), ".env\ntarget/\n").unwrap();
    fs::write(tree.join(".ckptignore"), "target/\n").unwrap();
    ws_sandbox::write(&tree, "target/build.out", "rebuild me");
    let one = id(&world.set_up(), "one");
    let adopted = world.doc(&["ws", "adopt", tree.to_str().unwrap()], 0);
    assert_eq!(text(&adopted, &["workspace", "workspace_id"]), one);
    let before = tip(&world, &one);
    let files = [
        ("a.txt", "edited\n"),
        ("handoff.md", "start here\n"),
        (".env", "SETTING=last\n"),
    ];
    for (name, body) in files {
        fs::write(tree.join(name), body).unwrap();
    }
    world.doc(&["ws", "release", &one], 0);
    let reclaim = ["ws", "reclaim", &one, "--keep-branch"];
    world.doc(&[&reclaim[..], &["--dry-run"]].concat(), 0);
    assert_eq!(tip(&world, &one), before);
    let done = world.doc(&[&reclaim[..], &["--yes"]].concat(), 0);
    let saved = text(&done, &["rescue_checkpoint"]);
    assert_ne!(saved, before);
    assert!(!tree.exists());
    assert_eq!(
        get(&world.run(0), &["removed"]).as_array().unwrap().len(),
        0
    );
    world.doc(&["gc", "--yes"], 0);

    let check = |dir: &Path| {
        for (name, body) in files {
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), body);
        }
        assert!(!dir.join("target").exists());
    };
    let fresh = world.at("rescued");
    let policy = checkpoint_fs::budget::BudgetPolicy::new();
    let result = checkpoint_recover::recover::recover(
        &world.store(),
        saved,
        Some(&fresh),
        false,
        &policy,
        false,
    )
    .unwrap();
    assert_eq!(result.exit_code, 0, "{}", result.receipt_json);
    check(&fresh);
    assert!(!fresh.join(".git").exists());

    world.doc(&["ws", "restore", &one, "--yes"], 0);
    check(&tree);
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), base);
    assert_eq!(
        git(&tree, &["branch", "--show-current"]).trim(),
        "agent/topic"
    );
    assert_eq!(id(&world.run(0), "one"), one);
    assert_eq!(tip(&world, &one), saved);
    let status = world.doc(&["protect", "status", "--verify"], 0);
    assert_eq!(state(&status, "one"), "protected");
    assert_eq!(text(row_of(&status), &["checkpoint"]), saved);
    assert_eq!(text(row_of(&status), &["verification"]), "verified");
}
