//! Which workspace a worktree is, when paths, ids and rules are not what they were.

use super::*;

/// Rewrite a word in the record of the workspace `id`.
fn edit_record(world: &World, id: &str, from: &str, to: &str) {
    let file = world.record_file(id);
    let was = fs::read_to_string(&file).unwrap();
    assert!(was.contains(from), "{was}");
    fs::write(&file, was.replace(from, to)).unwrap();
}

#[test]
fn a_worktree_at_the_path_of_a_tree_that_waits_elsewhere_is_saved() {
    for waits in ["quarantined", "held", "preserved", "damaged"] {
        let world = World::new(&format!("old-{waits}"));
        let old = id(&world.set_up(), "one");
        let (one, away) = (world.at("one"), world.at("away"));
        edit_record(
            &world,
            &old,
            "\"state\":\"ready\"",
            &format!("\"state\":\"{waits}\""),
        );
        // Its own folder, and that moved away by ckpt, is what `ws list` tells of.
        assert_eq!(state(&world.run(0), "one"), "left_alone", "{waits}");
        fs::rename(&one, &away).unwrap();
        assert_eq!(state(&world.run(0), "one"), "left_alone", "{waits}");
        fs::rename(&away, &one).unwrap();
        world.remove("one");
        world.add("one");
        let run = world.run(0);
        assert_eq!(state(&run, "one"), "protected", "{waits}");
        let new = id(&run, "one");
        assert_ne!(new, old);
        assert_eq!(world.head_file(&new, ".env"), "SECRET=one\n");
        // And it is the one that commands inside it mean.
        let out = world.ckpt_in(&world.at("one"), &["ws", "status"]);
        assert_eq!(out.code, 0, "{waits}: {}{}", out.stdout, out.stderr);
        let out = world.ckpt_in(&world.at("one"), &["ws", "save", ".", "--json"]);
        assert_eq!(out.code, 0, "{waits}: {}{}", out.stdout, out.stderr);
        assert!(world.states().contains(&(old, waits.to_string())));
    }
}

#[test]
fn an_id_that_two_worktrees_have_is_of_the_first_one_alone() {
    let world = World::new("twice");
    let one = id(&world.set_up(), "one");
    let two = world.add("two");
    fs::copy(
        git_dir(&world.at("one")).join("ckpt-id"),
        git_dir(&two).join("ckpt-id"),
    )
    .unwrap();
    // The copy is looked at in its turn, after and before the other.
    for _ in 0..2 {
        let run = world.run(0);
        assert_eq!(id(&run, "one"), one);
        assert_ne!(id(&run, "two"), one);
        assert_eq!(get(&run, &["removed"]).as_array().unwrap().len(), 0);
        assert_eq!(world.head_file(&one, ".env"), "SECRET=one\n");
        assert_eq!(world.head_file(&id(&run, "two"), ".env"), "SECRET=two\n");
    }
    assert!(world.states().iter().all(|(_, state)| state == "ready"));
}

#[test]
fn other_rules_of_what_is_left_out_are_a_change() {
    let world = World::new("rules");
    let (app, one) = (world.app(), world.at("one"));
    let exclude = app.join(".git/info/exclude");
    fs::write(&exclude, "target/\n").unwrap();
    built(&one.join("target"), 10);
    let it = id(&world.set_up(), "one");
    let has_output = || {
        let back = world.at("back-rules");
        let _ = fs::remove_dir_all(&back);
        let out = world.ckpt(&["materialize", &it, back.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        back.join("target/debug/out").exists()
    };
    assert!(!has_output());
    // An empty file says that nothing is left out; none says nothing.
    fs::write(app.join(".ckptignore"), "").unwrap();
    assert_eq!(state(&world.status(1), "one"), "not_protected");
    world.run(0);
    assert!(has_output());
    fs::remove_file(app.join(".ckptignore")).unwrap();
    world.run(0);
    assert!(!has_output());
    // Git does not ignore it any more, so it is no build output.
    let now = fs::read_to_string(&exclude)
        .unwrap()
        .replace("target/\n", "");
    fs::write(&exclude, now).unwrap();
    assert_eq!(state(&world.status(1), "one"), "not_protected");
    world.run(0);
    assert!(has_output());
}

#[test]
fn a_worktree_that_another_one_took_the_path_of_is_told_as_removed() {
    let world = World::new("reused");
    let old = id(&world.set_up(), "one");
    world.remove("one");
    world.add("one");
    let run = world.run(0);
    let removed = get(&run, &["removed"]).as_array().unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(text(&removed[0], &["workspace", "workspace_id"]), old);
}

/// HAZARDS H214.
#[test]
fn each_save_of_a_removed_worktree_comes_back_into_its_own_folder() {
    let world = World::new("both");
    let one = world.at("one");
    fs::write(one.join("late"), "x").unwrap();
    world.set_up();
    fs::remove_file(one.join(".env")).unwrap();
    let first = text(row(&world.run(0), "one"), &["checkpoint"]).to_string();
    git(
        &world.app(),
        &["worktree", "remove", "--force", one.to_str().unwrap()],
    );
    let run = world.run(0);
    let removed = &get(&run, &["removed"]).as_array().unwrap()[0];
    let commands = get(removed, &["recover"]).as_array().unwrap();
    assert_eq!(commands.len(), 2);
    for command in commands {
        let done = Command::new("sh")
            .args(["-c", command.as_str().unwrap()])
            .env("PATH", path_with(Path::new(BIN).parent().unwrap()))
            .output()
            .unwrap();
        assert!(done.status.success(), "{command:?}: {done:?}");
    }
    assert!(!world.at("one-recovered").join(".env").exists());
    assert!(world.at("one-recovered-before").join(".env").exists());
    assert!(!first.is_empty());
}

#[test]
fn a_worktree_below_a_link_is_one_worktree() {
    let world = World::new("linked");
    fs::create_dir(world.at("real")).unwrap();
    std::os::unix::fs::symlink(world.at("real"), world.at("link")).unwrap();
    let tree = world.add("link/two");
    // Git can have written either path down.
    let gitdir = git_dir(&tree).join("gitdir");
    fs::write(&gitdir, format!("{}/.git\n", tree.display())).unwrap();
    world.set_up();
    let doc = world.status(0);
    assert_eq!(get(&doc, &["worktrees"]).as_array().unwrap().len(), 2);
    for at in [tree, world.at("real/two")] {
        let doc = world.doc(&["protect", "--run", "--path", at.to_str().unwrap()], 0);
        assert_eq!(state(&doc, "two"), "protected");
    }
}

#[test]
fn an_id_that_cannot_be_read_concerns_its_worktree_alone() {
    type Spoil = fn(&Path);
    let spoils: [Spoil; 4] = [
        |file| fs::write(file, "").unwrap(),
        |file| fs::write(file, "nonsense\n").unwrap(),
        |file| fs::write(file, b"\xff\xfe\n").unwrap(),
        |file| {
            fs::rename(file, file.with_extension("old")).unwrap();
            std::os::unix::fs::symlink(file.with_extension("old"), file).unwrap();
        },
    ];
    for (n, spoil) in spoils.into_iter().enumerate() {
        let world = World::new(&format!("spoilt-{n}"));
        world.add("two");
        let doc = world.set_up();
        let (one, two) = (id(&doc, "one"), id(&doc, "two"));
        let file = git_dir(&world.at("one")).join("ckpt-id");
        let good = fs::read(&file).unwrap();
        spoil(&file);
        world.remove("two");
        assert_eq!(state(&world.status(1), "one"), "not_protected");
        let run = world.run(1);
        let why = text(row(&run, "one"), &["reason"]);
        assert!(why.contains("ckpt-id"), "{n}: {why}");
        let removed = get(&run, &["removed"]).as_array().unwrap();
        assert_eq!(removed.len(), 1, "{n}");
        assert_eq!(text(&removed[0], &["workspace", "workspace_id"]), two);
        fs::remove_file(&file).unwrap();
        fs::write(&file, good).unwrap();
        let run = world.run(0);
        assert_eq!(id(&run, "one"), one, "{n}");
        assert_eq!(world.states().len(), 2, "{n}: {:?}", world.states());
    }
}

/// Bare ones, whose worktrees are in the folder that has the store.
#[test]
fn two_repositories_with_one_store_do_not_forget_each_other() {
    let world = World::new("shared");
    let above = world.at("above");
    fs::create_dir(&above).unwrap();
    fs::write(above.join(".ckptignore"), "/a.git\n/b.git\n/a\n/b\n").unwrap();
    for name in ["a", "b"] {
        let bare = above.join(format!("{name}.git"));
        let app = world.app();
        git(
            &app,
            &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
        );
        let tree = above.join(name);
        git(
            &bare,
            &["worktree", "add", "-q", tree.to_str().unwrap(), "main"],
        );
    }
    assert_eq!(world.ckpt_in(&above, &["init"]).code, 0);
    assert_eq!(world.ckpt_in(&above, &["save"]).code, 0);
    let store = above.join(".checkpoints");
    let ckpt = |name: &str, args: &[&str]| {
        let all = [args, &["--store", store.to_str().unwrap()]].concat();
        let out = world.ckpt_in(&above.join(name), &all);
        assert_eq!(out.code, 0, "{name}: {}{}", out.stdout, out.stderr);
        out.stdout
    };
    ckpt("a", &["protect", "--run"]);
    ckpt("b", &["protect", "--run"]);
    for name in ["a", "b"] {
        let said = ckpt(name, &["protect", "status"]);
        assert!(said.contains("1 protected"), "{name}: {said}");
        assert!(!said.contains("never"), "{name}: {said}");
    }
}
