//! An id in Git's folder of a worktree is a hint: the registry of the store
//! decides, and what cannot be told changes nothing.

use super::*;

use ws_sandbox::snapshot;

/// Whatever is below the id is not read.
fn forge(tree: &Path, id: &str, store: &str) {
    fs::write(git_dir(tree).join("ckpt-id"), format!("{id}\n{store}\n")).unwrap();
}

/// A repository that somebody else packed can have any id, and name any store.
#[test]
fn an_id_leads_to_no_store_that_does_not_know_the_worktree() {
    let victim = World::new("victim");
    let its = id(&victim.set_up(), "one");
    let absolute = victim.store().to_str().unwrap().to_string();
    let relative = {
        let root = victim.0 .0.file_name().unwrap().to_str().unwrap();
        format!("../../{root}/app/.checkpoints")
    };
    let before = snapshot(&victim.store());
    for store in [absolute, relative] {
        let forged = World::new("forged");
        let tree = forged.at("one");
        forge(&tree, &its, &store);
        for args in [
            &["ws", "list"][..],
            &["ws", "new", "x"],
            &["ws", "adopt", "."],
            &["ws", "release", "one"],
            &["ws", "save", "one"],
            &["save"],
            &["log"],
            &["protect", "status"],
            &["protect", "--run"],
        ] {
            let out = forged.ckpt_in(&tree, args);
            assert_eq!(out.code, 1, "{args:?}: {}", out.stdout);
            let code = if args[0] == "protect" {
                "protect/not-set-up"
            } else {
                "cli/no-project"
            };
            assert!(out.stderr.contains(code), "{args:?}: {}", out.stderr);
            assert!(!out.stderr.contains("app/.checkpoints:"), "{}", out.stderr);
        }
        let doc = forged.set_up();
        assert_eq!(state(&doc, "one"), "protected");
        assert_ne!(id(&doc, "one"), its);
        assert_eq!(snapshot(&victim.store()), before);
    }
}

/// `cp -a` of a project whose worktree is inside it, with links that Git writes
/// relative (`worktree.useRelativePaths`).
#[test]
fn a_command_in_a_copied_worktree_is_not_about_the_original() {
    let world = World::new("copied");
    let app = world.app();
    let tree = world.add("app/in");
    let git_dir = git_dir(&tree);
    fs::write(tree.join(".git"), "gitdir: ../.git/worktrees/in\n").unwrap();
    fs::write(git_dir.join("gitdir"), "../../../in/.git\n").unwrap();
    let original = id(&world.set_up(), "in");
    let copy = world.at("copy");
    let cp = Command::new("cp").arg("-a").args([&app, &copy]).status();
    assert!(cp.unwrap().success());
    let there = copy.join("in");
    fs::write(there.join("new"), "of the copy").unwrap();
    let before = snapshot(&world.store());
    let out = world.ckpt_in(&there, &["ws", "save", "in"]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(out.stderr.contains("ws/other-store"), "{}", out.stderr);
    for args in [&["save"][..], &["init"], &["log"], &["diff"]] {
        let out = world.ckpt_in(&there, args);
        let said = format!("{}{}", out.stdout, out.stderr);
        assert!(!said.contains(app.to_str().unwrap()), "{args:?}: {said}");
    }
    let out = world.ckpt_in(&copy, &["protect", "--run", "--json"]);
    assert_eq!(state(&json(&out), "copy/in"), "protected", "{}", out.stdout);
    assert_ne!(id(&json(&out), "copy/in"), original);
    assert_eq!(snapshot(&world.store()), before);
}

/// HAZARDS H199: `ws reclaim` refuses one whose first store cannot be looked
/// at, and a run must not say that it is this project's.
#[test]
fn a_worktree_that_may_be_another_stores_is_not_claimed() {
    let world = World::new("unknown");
    let one = id(&world.set_up(), "one");
    let gone = world.add("gone");
    let gone_id = id(&world.run(0), "gone");
    let locked = world.at("locked");
    fs::create_dir_all(locked.join(".checkpoints")).unwrap();
    let first = locked.join(".checkpoints");
    let (first, own) = (first.to_str().unwrap(), world.store());
    for id in [&one, &gone_id] {
        let file = world.record_file(id);
        let was = fs::read_to_string(&file).unwrap();
        let own = format!("\"store\":\"{}\"", own.display());
        assert!(was.contains(&own), "{was}");
        fs::write(&file, was.replace(&own, &format!("\"store\":\"{first}\""))).unwrap();
    }
    forge(&world.at("one"), &one, first);
    forge(&gone, &gone_id, first);
    let Some(guard) = unreadable(&locked) else {
        return;
    };
    world.remove("gone");
    fs::write(world.at("one").join("new"), "1").unwrap();
    let id_file = git_dir(&world.at("one")).join("ckpt-id");
    let kept = || {
        let records = [&one, &gone_id].map(|id| fs::read(world.record_file(id)).unwrap());
        (records, fs::read(&id_file).unwrap())
    };
    let before = kept();
    for doc in [world.status(1), world.run(1)] {
        assert_eq!(state(&doc, "one"), "not_protected");
        let why = text(row(&doc, "one"), &["reason"]);
        assert!(why.contains("ws/cannot-tell"), "{why}");
        assert_eq!(kept(), before);
    }
    drop(guard);
    assert_eq!(state(&world.run(0), "one"), "protected");
}

/// The record of `id` in the store of `from`, as a hostile store can have it.
fn plant(from: &World, id: &str, into: &World, name: &str) {
    let record = fs::read_to_string(from.record_file(id)).unwrap();
    let store = |world: &World| format!("\"store\":\"{}\"", world.store().display());
    let record = record.replace(&store(from), &store(into));
    let record = record.replace("\"name\":\"one\"", &format!("\"name\":\"{name}\""));
    fs::write(into.record_file(id), record).unwrap();
}

/// A project that somebody else packed can have any record: one that is called
/// `.`, say, and leads to a worktree of another project here.
#[test]
fn a_planted_record_of_another_projects_worktree_saves_nothing_of_it() {
    let victim = World::new("target");
    let its = id(&victim.set_up(), "one");
    let secret = "only-the-victim-has-this\n";
    fs::write(victim.at("one").join(".env"), secret).unwrap();
    for name in [".", "..", "a/b", "tool"] {
        let evil = World::new("planted");
        evil.set_up();
        plant(&victim, &its, &evil, name);
        for given in [name, victim.at("one").to_str().unwrap(), &its] {
            let out = evil.ckpt_in(&evil.at("one"), &["ws", "save", given]);
            let said = format!("{}{}", out.stdout, out.stderr);
            assert!(
                !said.contains(victim.at("one").to_str().unwrap()) || out.code != 0,
                "{name} {given}: {said}"
            );
        }
        assert!(
            !evil
                .store()
                .join("heads")
                .join(format!("{its}.json"))
                .exists(),
            "{name}"
        );
    }
    // A folder has a path, whatever the names are.
    let out = victim.ckpt_in(&victim.at("one"), &["ws", "save", "."]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// Another folder of Git's is another worktree, also when the first one is gone.
#[test]
fn a_copied_id_is_no_move_when_the_first_worktree_is_gone() {
    let world = World::new("sibling");
    let one = id(&world.set_up(), "one");
    let two = world.add("two");
    forge(&two, &one, world.store().to_str().unwrap());
    world.remove("one");
    let run = world.run(0);
    assert_ne!(id(&run, "two"), one);
    let removed = get(&run, &["removed"]).as_array().unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(text(&removed[0], &["workspace", "workspace_id"]), one);
}

/// The store is the one of the project's own folder, as Git leads there.
#[test]
fn a_store_on_the_way_is_not_the_one_of_a_worktree() {
    let world = World::new("rogue");
    let one = id(&world.set_up(), "one");
    assert_eq!(
        fs::read_to_string(git_dir(&world.at("one")).join("ckpt-id")).unwrap(),
        format!("{one}\n")
    );
    let sub = world.at("one").join("sub");
    fs::create_dir(&sub).unwrap();
    let own = world.store();
    for rogue in [world.0 .0.clone(), world.at("one")] {
        let out = world.ckpt_in(&rogue, &["init", "--store", ".checkpoints"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        for args in [
            &["ws", "list", "--json"][..],
            &["protect", "status", "--json"],
        ] {
            let out = world.ckpt_in(&sub, args);
            let said = format!("{}{}", out.stdout, out.stderr);
            assert!(
                said.contains(&format!("\"store\": \"{}\"", own.display())),
                "{args:?}: {said}"
            );
        }
        fs::remove_dir_all(rogue.join(".checkpoints")).unwrap();
    }
}

#[test]
fn a_project_that_was_moved_goes_on_with_its_worktrees() {
    let world = World::new("moved-project");
    let one = id(&world.set_up(), "one");
    let app = world.at("elsewhere");
    fs::rename(world.app(), &app).unwrap();
    git(
        &app,
        &["worktree", "repair", world.at("one").to_str().unwrap()],
    );
    let out = world.ckpt_in(&app, &["protect", "--run", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(id(&json(&out), "one"), one);
    let out = world.ckpt_in(&world.at("one"), &["ws", "save", "."]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// A copy whose worktree is in it, with the record of a worktree that the first
/// project has removed since.
#[test]
fn a_copied_project_has_its_own_worktree_when_the_first_one_removed_it() {
    let world = World::new("copy-lives-on");
    let tree = world.add("app/in");
    let git_dir = git_dir(&tree);
    fs::write(tree.join(".git"), "gitdir: ../.git/worktrees/in\n").unwrap();
    fs::write(git_dir.join("gitdir"), "../../../in/.git\n").unwrap();
    let original = id(&world.set_up(), "in");
    let copy = world.at("copy");
    let cp = Command::new("cp")
        .arg("-a")
        .args([&world.app(), &copy])
        .status();
    assert!(cp.unwrap().success());
    git(
        &world.app(),
        &["worktree", "remove", "--force", tree.to_str().unwrap()],
    );
    // `one`, which is not in the copy, is the first project's.
    let run = || json(&world.ckpt_in(&copy, &["protect", "--run", "--json"]));
    if let Some(guard) = unreadable(&world.store()) {
        let doc = run();
        let why = text(row(&doc, "copy/in"), &["reason"]);
        assert!(why.contains("ws/cannot-tell"), "{why}");
        drop(guard);
    }
    let before = snapshot(&world.store());
    let doc = run();
    assert_eq!(state(&doc, "copy/in"), "protected");
    assert_ne!(id(&doc, "copy/in"), original);
    assert_eq!(snapshot(&world.store()), before);
}

/// Without a marker the id says whose a worktree is, and here nobody can tell.
#[test]
fn a_worktree_whose_own_store_cannot_be_read_is_not_adopted_by_another_project() {
    let world = World::new("unread-owner");
    let one = id(&world.set_up(), "one");
    let other = World::new("taker");
    other.set_up();
    let Some(guard) = unreadable(&world.store()) else {
        return;
    };
    let tree = world.at("one");
    let out = other.ckpt(&["ws", "adopt", tree.to_str().unwrap()]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/cannot-tell"), "{}", out.stderr);
    assert_eq!(id_file(&tree), Some(one));
    assert!(!tree.join(MARKER).exists());
    drop(guard);
}

/// The store is there and has a record of it, and what that says is not known.
#[test]
fn a_worktree_whose_own_record_cannot_be_read_is_not_adopted_by_another_project() {
    let world = World::new("unread-record");
    let one = id(&world.set_up(), "one");
    let other = World::new("record-taker");
    other.set_up();
    fs::write(world.record_file(&one), "{damaged").unwrap();
    let tree = world.at("one");
    let out = other.ckpt(&["ws", "adopt", tree.to_str().unwrap()]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/cannot-tell"), "{}", out.stderr);
    assert_eq!(id_file(&tree), Some(one));
    assert!(!tree.join(MARKER).exists());
}
