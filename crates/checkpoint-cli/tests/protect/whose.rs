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
        let out = world.ckpt(&["ws", "adopt", world.at("one").to_str().unwrap(), "--json"]);
        assert_eq!(out.code, 0, "{waits}: {}{}", out.stdout, out.stderr);
        assert_eq!(text(&json(&out), &["workspace", "workspace_id"]), new);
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

#[test]
fn a_worktree_that_git_moved_below_a_link_is_followed_to_its_real_place() {
    let world = World::new("moved-link");
    let old = id(&world.set_up(), "one");
    fs::create_dir(world.at("real")).unwrap();
    std::os::unix::fs::symlink(world.at("real"), world.at("link")).unwrap();
    let (one, two) = (world.at("one"), world.at("link/two"));
    let paths = [one.to_str().unwrap(), two.to_str().unwrap()];
    git(&world.app(), &["worktree", "move", paths[0], paths[1]]);
    // Git can have written either path down.
    fs::write(git_dir(&two).join("gitdir"), format!("{}/.git\n", paths[1])).unwrap();
    world.add("one");
    // The new one at the old path is all that this run looks at.
    world.doc(&["protect", "--run", "--path", paths[0]], 0);
    let record = fs::read_to_string(world.record_file(&old)).unwrap();
    assert!(record.contains("/real/two\""), "{record}");
    let out = world.ckpt(&["ws", "save", &old]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(id(&world.run(0), "two"), old);
}

/// What a save leaves out is not looked into, so what it leaves out is asked
/// again each time.
#[test]
fn what_is_build_output_no_more_is_a_change() {
    type Change = fn(&Path);
    let changes: [(&str, Change); 4] = [
        ("tracked", |tree| {
            drop(git(tree, &["add", "-f", "target/debug/out"]))
        }),
        ("untagged", |tree| {
            fs::write(tree.join("target/CACHEDIR.TAG"), "mine").unwrap()
        }),
        ("repository", |tree| {
            fs::write(tree.join("target/debug/deps/HEAD"), "x").unwrap();
            fs::create_dir(tree.join("target/debug/deps/.jj")).unwrap();
        }),
        ("rules", |tree| {
            fs::write(tree.join(".ckptignore"), ".ckptignore\n/other\n").unwrap()
        }),
    ];
    for (what, change) in changes {
        let world = World::new(what);
        let one = world.at("one");
        fs::write(world.app().join(".git/info/exclude"), "target/\n").unwrap();
        built(&one.join("target"), 10);
        fs::create_dir(one.join("target/debug/deps")).unwrap();
        if what == "rules" {
            fs::write(one.join(".ckptignore"), ".ckptignore\n/target\n").unwrap();
        }
        let it = id(&world.set_up(), "one");
        change(&one);
        fs::write(one.join("target/debug/out"), "work").unwrap();
        assert_eq!(state(&world.status(1), "one"), "not_protected", "{what}");
        assert_eq!(state(&world.run(0), "one"), "protected", "{what}");
        assert_eq!(world.head_file(&it, "target/debug/out"), "work", "{what}");
    }
}

/// A notice names eight of them and counts the rest.
#[test]
fn a_nested_worktree_of_another_repository_is_named_beside_many_own_ones() {
    let world = World::new("nested");
    let one = world.at("one");
    let nested: Vec<String> = (0..9).map(|n| format!("one/in{n}")).collect();
    nested.iter().for_each(|name| drop(world.add(name)));
    let ignored = world.add("one/ignored/in");
    let other = world.at("other");
    git(&world.app(), &["clone", "-q", ".", other.to_str().unwrap()]);
    let foreign = one.join("zz");
    let add = ["worktree", "add", "-q", "--detach"];
    git(&other, &[&add[..], &[foreign.to_str().unwrap()]].concat());
    fs::write(one.join(".ckptignore"), "/ignored\n").unwrap();
    let left_out = |doc: &JsonValue| {
        let said = get(row(doc, "one"), &["left_out"]).as_array().unwrap();
        said.iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let said = left_out(&world.set_up());
    let named = "zz (linked-git-worktree) [files/nested-worktree-skipped]";
    assert_eq!(said, [named]);
    // One that is away is not among those that the save met.
    fs::remove_dir_all(world.at("one/in3")).unwrap();
    fs::remove_dir_all(&ignored).unwrap();
    let said = left_out(&world.run(1));
    assert_eq!(said, [named]);
}

#[test]
fn status_in_a_nested_worktree_that_nobody_registered_is_about_that_one() {
    let world = World::new("nested-status");
    world.set_up();
    let sub = world.add("one/in").join("sub");
    fs::create_dir(&sub).unwrap();
    for dir in [&world.at("one/in"), &sub] {
        let out = world.ckpt_in(dir, &["ws", "status"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let first = out.stdout.lines().next().unwrap();
        assert!(first.ends_with("one/in"), "{}", out.stdout);
        assert!(out.stdout.contains("not registered"), "{}", out.stdout);
    }
    world.run(0);
    let out = world.ckpt_in(&sub, &["ws", "status"]);
    assert!(!out.stdout.contains("not registered"), "{}", out.stdout);
    // Below the project's own folder too.
    let sub = world.add("app/in").join("sub");
    fs::create_dir(&sub).unwrap();
    let out = world.ckpt_in(&sub, &["ws", "status"]);
    let first = out.stdout.lines().next().unwrap();
    assert!(first.ends_with("app/in"), "{}", out.stdout);
    assert!(out.stdout.contains("not registered"), "{}", out.stdout);
}

/// `.*` matches the name that a look has for the worktree itself.
#[test]
fn no_rule_hides_the_whole_worktree() {
    for rule in [".*", "."] {
        let world = World::new("dots");
        fs::write(world.at("one").join(".ckptignore"), format!("{rule}\n")).unwrap();
        world.set_up();
        assert_eq!(state(&world.status(0), "one"), "protected");
        // No other entry of the folder: that would change the folder's own time.
        fs::write(world.at("one").join("a.txt"), "changed").unwrap();
        assert_eq!(state(&world.status(1), "one"), "not_protected", "{rule}");
    }
}

/// `status` looks at what a reclaim could take, beside another look.
#[test]
fn two_looks_at_a_released_worktree_do_not_shut_each_other_out() {
    let world = World::new("looks");
    let one = id(&world.set_up(), "one");
    assert_eq!(world.ckpt(&["ws", "release", "one"]).code, 0);
    let lock = world
        .store()
        .join(format!("workspaces/.reclaim-{one}.lock"));
    let lock = fs::File::options()
        .create(true)
        .append(true)
        .open(lock)
        .unwrap();
    lock.lock_shared().unwrap();
    assert_eq!(state(&world.status(0), "one"), "protected");
    lock.unlock().unwrap();
    lock.lock().unwrap();
    assert_eq!(state(&world.status(0), "one"), "left_alone");
    let busy = world.doc(&["protect", "status", "--verify"], 1);
    assert_eq!(state(&busy, "one"), "left_alone");
    assert_eq!(text(row(&busy, "one"), &["verification"]), "not_checked");
}

#[test]
fn a_back_link_over_a_link_and_its_parent_leads_where_the_system_goes() {
    let world = World::new("dotdot");
    fs::create_dir_all(world.at("real/deep")).unwrap();
    std::os::unix::fs::symlink(world.at("real/deep"), world.at("link")).unwrap();
    let two = world.add("real/two");
    let over = world.at("link").join("../two/.git");
    fs::write(
        git_dir(&two).join("gitdir"),
        format!("{}\n", over.display()),
    )
    .unwrap();
    let two = id(&world.set_up(), "two");
    assert!(!two.is_empty());
}

#[test]
fn a_preserved_workspace_has_no_claim_on_a_new_worktree_at_its_path() {
    let world = World::new("kept");
    let old = id(&world.set_up(), "one");
    edit_record(
        &world,
        &old,
        "\"state\":\"ready\"",
        "\"state\":\"preserved\"",
    );
    let at = world.at("one");
    let adopt = ["ws", "adopt", at.to_str().unwrap(), "--json"];
    let out = world.ckpt(&adopt);
    assert!(out.stdout.contains("ws/preserved"), "{}", out.stdout);
    world.remove("one");
    world.add("one");
    let out = world.ckpt(&adopt);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_ne!(text(&json(&out), &["workspace", "workspace_id"]), old);
}

/// HAZARDS H214: the last save can be of a worktree that was being deleted.
#[test]
fn a_removed_worktree_is_shown_with_its_earlier_saves() {
    let world = World::new("both");
    let one = world.at("one");
    world.set_up();
    let whole = text(row(&world.status(0), "one"), &["checkpoint"]).to_string();
    fs::remove_file(one.join(".env")).unwrap();
    world.run(0);
    git(
        &world.app(),
        &["worktree", "remove", "--force", one.to_str().unwrap()],
    );
    let out = world.ckpt(&["protect", "--run"]).stdout;
    let line = out
        .lines()
        .find(|line| line.contains("earlier saves of it"));
    let line = line.unwrap_or_else(|| panic!("{out}"));
    let command = line.split('`').nth(1).unwrap();
    let done = Command::new("sh")
        .args(["-c", command])
        .env("PATH", path_with(Path::new(BIN).parent().unwrap()))
        .output()
        .unwrap();
    let listed = String::from_utf8_lossy(&done.stdout).into_owned();
    assert!(
        done.status.success() && listed.contains(&whole[..8]),
        "{command}: {done:?}"
    );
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
        assert!(said.contains("1 up to date"), "{name}: {said}");
        assert!(!said.contains("run: never"), "{name}: {said}");
    }
    // One timer would save the worktrees of one of them.
    let args = ["protect", "--auto", "--store", store.to_str().unwrap()];
    let out = world.ckpt_in(&above.join("a"), &args);
    assert!(out.stderr.contains("protect/bare"), "{}", out.stderr);
    assert_eq!(world.units(), Vec::<PathBuf>::new());
}

/// No name that ckpt makes up is one that it would refuse to read.
#[test]
fn a_folder_with_any_name_gets_one_record_that_can_be_read() {
    let world = World::new("names");
    let long = "\u{6f22}".repeat(80);
    for name in ["foo\\bar", "--.", "--..", "-m", long.as_str()] {
        world.add(name);
    }
    // Two of one name get a number, which must not make a flag of it.
    for dir in ["a", "b"] {
        fs::create_dir(world.at(dir)).unwrap();
        world.add(&format!("{dir}/-"));
    }
    let first = world.set_up();
    assert_eq!(get(&first, &["protected"]).as_int(), Some(8));
    let again = world.run(0);
    assert_eq!(get(&again, &["registered"]).as_int(), Some(0));
    // Which ends with 3 for a damaged record.
    assert_eq!(world.states().len(), 8);
}

/// The marker of `ws adopt` still names the store of before.
#[test]
fn a_run_writes_no_marker_after_the_project_was_moved() {
    let world = World::new("moved-marker");
    world.set_up();
    let tree = world.at("one");
    assert_eq!(world.ckpt(&["ws", "adopt", tree.to_str().unwrap()]).code, 0);
    let app = world.at("elsewhere");
    fs::rename(world.app(), &app).unwrap();
    git(&app, &["worktree", "repair", tree.to_str().unwrap()]);
    fs::write(tree.join("new"), "1").unwrap();
    let before = fs::read(tree.join(MARKER)).unwrap();
    for args in [&["protect", "--run"][..], &["protect", "status"]] {
        let out = world.ckpt_in(&app, args);
        assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(fs::read(tree.join(MARKER)).unwrap(), before, "{args:?}");
    }
}

/// Such a store goes with the worktree that it is to protect.
#[test]
fn a_store_in_a_worktree_or_a_subfolder_is_not_taken() {
    let world = World::new("store-within");
    let sub = world.app().join("sub");
    fs::create_dir(&sub).unwrap();
    for dir in [world.at("one"), sub] {
        let out = world.ckpt_in(&dir, &["init", "--store", ".checkpoints"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let store = dir.join(".checkpoints");
        for args in [
            &["protect"][..],
            &["protect", "--run"],
            &["protect", "status"],
        ] {
            let args = [args, &["--store", store.to_str().unwrap()]].concat();
            let out = world.ckpt(&args);
            assert_eq!(out.code, 1, "{args:?}: {}", out.stdout);
            let code = "protect/store-elsewhere";
            assert!(out.stderr.contains(code), "{args:?}: {}", out.stderr);
        }
    }
    assert_eq!(id_file(&world.at("one")), None);
}

/// `status` changes nothing in the store, and so makes no lock file either.
#[test]
fn a_look_makes_no_lock_file() {
    let world = World::new("no-lock-file");
    let one = id(&world.set_up(), "one");
    let lock = world
        .store()
        .join(format!("workspaces/.reclaim-{one}.lock"));
    assert_eq!(world.ckpt(&["ws", "release", "one"]).code, 0);
    fs::remove_file(&lock).unwrap();
    assert_eq!(state(&world.status(0), "one"), "protected");
    assert!(!lock.exists());
}

#[test]
fn a_store_named_through_a_link_is_the_projects_each_time() {
    let world = World::new("linked-store");
    let link = world.at("link-app");
    std::os::unix::fs::symlink(world.app(), &link).unwrap();
    let store = link.join(".checkpoints");
    let named = ["--store", store.to_str().unwrap()];
    for args in [
        &["protect"][..],
        &["protect"],
        &["protect", "--run"],
        &["protect", "status"],
    ] {
        let doc = world.doc(&[args, &named].concat(), 0);
        assert_eq!(state(&doc, "one"), "protected", "{args:?}");
    }
}
