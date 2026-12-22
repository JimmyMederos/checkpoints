use super::{fs, root_line, Command, Path, World};

// ----------------------------------------- H64: a workspace tree is not the project

#[test]
fn h64_a_workspace_tree_is_never_saved_onto_the_projects_head() {
    let w = World::initialised_and_saved("workspace");
    let tree = w.proj().join("trees/ws1");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(tree.join("src/lib.rs"), "pub fn ws() {}\n").unwrap();
    let adopt = w.run(
        &w.proj(),
        &["ws", "adopt", tree.to_str().unwrap(), "--name", "ws1"],
    );
    assert_eq!(adopt.code, 0, "{}{}", adopt.stdout, adopt.stderr);
    assert!(tree.join(".checkpoint-workspace").exists());
    let before = w.heads(&w.proj());

    // From inside the tree, with the store found above it.
    let out = w.run(&tree.join("src"), &["save"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/workspace-tree]"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("ckpt ws save"), "{}", out.stderr);
    // Naming the tree as the root does not get round it, nor does naming both.
    for args in [
        vec!["save", "--root", tree.to_str().unwrap()],
        vec![
            "save",
            "--root",
            tree.to_str().unwrap(),
            "--store",
            w.store().to_str().unwrap(),
        ],
    ] {
        let out = w.run(&w.proj(), &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [save/workspace-tree]"),
            "{}",
            out.stderr
        );
    }
    assert_eq!(w.heads(&w.proj()), before, "the project's head moved");
    // The command it names is the one that works.
    let ws = w.run(&w.proj(), &["ws", "save", "ws1"]);
    assert_eq!(ws.code, 0, "{}{}", ws.stdout, ws.stderr);
}

#[test]
fn h69_ws_adopt_needs_a_path_and_never_adopts_the_project_itself() {
    let w = World::initialised_and_saved("adopt");
    let deep = w.proj().join("src/deep");
    // No path: a usage error, nothing registered, no marker anywhere.
    let out = w.run(&deep, &["ws", "adopt"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [cli/usage]"),
        "{}",
        out.stderr
    );
    assert!(!deep.join(".checkpoint-workspace").exists());
    // The project directory is not a workspace of itself, however it is named.
    for target in [".", w.proj().to_str().unwrap()] {
        let out = w.run(&w.proj(), &["ws", "adopt", target]);
        assert_eq!(out.code, 1, "{target}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [ws/adopt-project-root]"),
            "{}",
            out.stderr
        );
        assert!(!w.proj().join(".checkpoint-workspace").exists());
    }
    let out = w.run(&deep, &["ws", "adopt", w.proj().to_str().unwrap()]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    // A tree that is not the project is adopted as before.
    let tree = w.base.join("ws1");
    fs::create_dir_all(&tree).unwrap();
    let out = w.run(&deep, &["ws", "adopt", tree.to_str().unwrap()]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn h64_a_registered_workspace_whose_marker_was_deleted_is_still_a_workspace() {
    let w = World::initialised_and_saved("no-marker");
    let tree = w.proj().join("trees/ws2");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(
        tree.join("src/lib.rs"),
        "pub fn ws() {}
",
    )
    .unwrap();
    let adopt = w.run(
        &w.proj(),
        &["ws", "adopt", tree.to_str().unwrap(), "--name", "ws2"],
    );
    assert_eq!(adopt.code, 0, "{}{}", adopt.stdout, adopt.stderr);
    fs::remove_file(tree.join(".checkpoint-workspace")).unwrap();
    let before = w.heads(&w.proj());
    for (cwd, args) in [
        (tree.join("src"), vec!["save"]),
        (w.proj(), vec!["save", "--root", tree.to_str().unwrap()]),
    ] {
        let out = w.run(&cwd, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [save/workspace-tree]"),
            "{}",
            out.stderr
        );
    }
    assert_eq!(w.heads(&w.proj()), before);
    // The project itself, and unregistered subdirectories, still save.
    fs::write(
        w.proj().join("README.md"),
        "changed
",
    )
    .unwrap();
    let out = w.run(&w.proj().join("src"), &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn ws_verbs_inside_a_sibling_tree_use_the_store_its_marker_names() {
    // A sibling of the project (a git worktree beside it) has no
    // `.checkpoints` above it: `ws status` there always found the store
    // through the marker, and the other `ws` verbs now do too.
    let w = World::initialised_and_saved("sibling");
    let tree = w.home().join("proj-agent1");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(tree.join("src/lib.rs"), "pub fn agent() {}\n").unwrap();
    let adopt = w.run(
        &w.proj(),
        &["ws", "adopt", tree.to_str().unwrap(), "--name", "agent1"],
    );
    assert_eq!(adopt.code, 0, "{}{}", adopt.stdout, adopt.stderr);
    let store_line = format!("store: {}", w.store().display());
    for (cwd, args) in [
        (tree.clone(), vec!["ws", "save", "agent1"]),
        (tree.clone(), vec!["ws", "save", "."]),
        (tree.join("src"), vec!["ws", "save", ".."]),
        (tree.join("src"), vec!["ws", "release", "agent1"]),
        (tree.join("src"), vec!["ws", "release", "agent1", "--undo"]),
        (tree.clone(), vec!["ws", "list"]),
        (tree.clone(), vec!["ws", "reclaim", "agent1", "--dry-run"]),
    ] {
        let out = w.run(&cwd, &args);
        assert!(
            out.code == 0 && !out.stderr.contains("cli/no-project"),
            "{args:?}: {}{}",
            out.stdout,
            out.stderr
        );
        if args[1] != "list" && args[1] != "reclaim" {
            assert!(out.stdout.contains(&store_line), "{args:?}: {}", out.stdout);
        }
    }
    let json = w.run(&tree, &["ws", "save", "agent1", "--json"]);
    assert!(
        json.stdout
            .contains(&format!("\"store\": \"{}\"", w.store().display())),
        "{}",
        json.stdout
    );
    // A marker that cannot be parsed refuses; it is never skipped.
    fs::write(tree.join(".checkpoint-workspace"), "not json").unwrap();
    let out = w.run(&tree, &["ws", "save", "agent1"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [ws/status-identity]"),
        "{}",
        out.stderr
    );
}

#[cfg(target_os = "linux")]
/// The refusal of `args` in `cwd`, and the command it says to use.
fn told(w: &World, cwd: &Path, code: &str, args: &[&str]) -> String {
    let out = w.run(cwd, args);
    assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
    let said = out.stderr;
    assert!(said.starts_with(&format!("REFUSED [{code}]")), "{said}");
    assert!(said.contains("is the workspace agent1 of"), "{said}");
    assert!(!said.contains("run `ckpt init"), "{said}");
    said.split('`')
        .find(|part| part.starts_with("ckpt ") && part.len() > "ckpt ".len() + args[0].len())
        .unwrap_or_else(|| panic!("{args:?} names no command: {said}"))
        .to_string()
}

/// Runs `command` as a user would paste it.
#[cfg(target_os = "linux")]
fn pasted(w: &World, cwd: &Path, command: &str) -> String {
    let bin = Path::new(super::BIN).parent().unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new("sh")
        .args(["-c", command])
        .current_dir(cwd)
        .env("HOME", w.home())
        .env("PATH", path)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{command}: {said}{err}");
    said
}

#[cfg(target_os = "linux")]
#[test]
fn verbs_in_a_workspace_beside_the_project_name_it_and_the_command_that_works() {
    let w = World::initialised_and_saved("in-ws");
    // A quote in the path: the commands are pasted into a shell.
    let tree = w.home().join("agent's tree");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(tree.join("src/lib.rs"), "one\n").unwrap();
    let adopt = ["ws", "adopt", tree.to_str().unwrap(), "--name", "agent1"];
    assert_eq!(w.run(&w.proj(), &adopt).code, 0);
    let src = tree.join("src");
    let code = "cli/workspace-tree";

    // Before its first save there is no head to look at.
    assert_eq!(told(&w, &src, code, &["log"]), "ckpt ws save agent1");
    let save = told(&w, &src, "save/workspace-tree", &["save"]);
    assert_eq!(save, "ckpt ws save agent1");
    pasted(&w, &src, &save);
    fs::write(src.join("lib.rs"), "two\n").unwrap();

    assert!(pasted(&w, &src, &told(&w, &src, code, &["log"])).contains("first save"));
    pasted(&w, &src, &told(&w, &src, code, &["show"]));
    let diff = pasted(&w, &src, &told(&w, &src, code, &["diff"]));
    assert!(
        diff.contains("src/lib.rs") && diff.contains("+two"),
        "{diff}"
    );
    let head =
        checkpoint_format::parse_json(&w.run(&w.proj(), &["ws", "list", "--json"]).stdout).unwrap();
    let rows = head.as_object().unwrap().get("workspaces").unwrap();
    let id = rows.as_array().unwrap()[0].as_object().unwrap();
    let id = id
        .get("workspace_id")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let take = told(&w, &src, code, &["take", &id, "--yes", "--", "src/lib.rs"]);
    pasted(&w, &src, &take);
    // Without paths `take` refuses, so what it says has a place for them; an
    // argument that a terminal would act on is not repeated.
    for paths in [
        vec!["take", &id],
        vec!["take", &id, "--", "a\u{1b}[31m\u{7}"],
    ] {
        let take = told(&w, &src, code, &paths);
        assert!(take.ends_with(" -- <path>..."), "{take:?}");
    }
    let load = told(&w, &src, code, &["load", &id, "--yes"]);
    assert!(load.starts_with("ckpt restore-files"), "{load}");
    pasted(&w, &src, &load);
    // What it says are dry runs.
    assert_eq!(fs::read_to_string(src.join("lib.rs")).unwrap(), "two\n");
}

#[cfg(target_os = "linux")]
#[test]
fn init_in_a_workspace_refuses_and_a_stated_store_is_made() {
    let w = World::initialised_and_saved("ws-init");
    let tree = w.home().join("agent1");
    fs::create_dir_all(tree.join("src")).unwrap();
    let adopt = ["ws", "adopt", tree.to_str().unwrap(), "--name", "agent1"];
    assert_eq!(w.run(&w.proj(), &adopt).code, 0);
    for cwd in [tree.clone(), tree.join("src")] {
        assert_eq!(
            told(&w, &cwd, "cli/workspace-tree", &["init"]),
            "ckpt ws save agent1"
        );
        assert!(!cwd.join(".checkpoints").exists());
    }
    // The store of the project itself, again.
    assert_eq!(w.run(&w.proj(), &["init"]).code, 0);
    // A copy of a workspace is not the workspace.
    let copy = w.home().join("copy");
    fs::create_dir(&copy).unwrap();
    let marker = ".checkpoint-workspace";
    fs::copy(tree.join(marker), copy.join(marker)).unwrap();
    let out = w.run(&copy, &["save"]);
    assert!(
        out.stderr.starts_with("REFUSED [cli/no-project]"),
        "{}",
        out.stderr
    );
    assert_eq!(w.run(&copy, &["init"]).code, 0);
    // A separate project inside a workspace says where its store goes.
    let out = w.run(&tree.join("src"), &["init", "--store", ".checkpoints"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    // Whose workspace it is cannot be told while its store is away.
    fs::remove_dir_all(tree.join("src/.checkpoints")).unwrap();
    fs::rename(w.store(), w.base.join("away")).unwrap();
    for verb in ["init", "save"] {
        let out = w.run(&tree, &[verb]);
        assert_eq!(out.code, 1, "{verb}: {}", out.stdout);
        assert!(
            out.stderr.starts_with("REFUSED [ws/status-identity]"),
            "{}",
            out.stderr
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_store_in_home_does_not_hide_the_workspace() {
    let w = World::initialised_and_saved("ws-below-home");
    let tree = w.home().join("agent1");
    fs::create_dir(&tree).unwrap();
    let adopt = ["ws", "adopt", tree.to_str().unwrap(), "--name", "agent1"];
    assert_eq!(w.run(&w.proj(), &adopt).code, 0);
    assert_eq!(w.run(&w.home(), &["init"]).code, 0);
    let code = "cli/workspace-tree";
    assert_eq!(told(&w, &tree, code, &["log"]), "ckpt ws save agent1");
    assert_eq!(told(&w, &tree, code, &["init"]), "ckpt ws save agent1");
    let save = told(&w, &tree, "save/workspace-tree", &["save"]);
    assert_eq!(save, "ckpt ws save agent1");
}

// ------------------------------- H65: the directory must be the one that was saved

#[test]
fn h65_a_copied_project_does_not_save_into_the_original_store_unless_told_to() {
    let w = World::initialised_and_saved("copied");
    let copy = w.home().join("proj-copy");
    let status = Command::new("cp")
        .arg("-a")
        .arg(w.proj())
        .arg(&copy)
        .status()
        .unwrap();
    assert!(status.success());
    fs::write(copy.join("README.md"), "edited in the copy\n").unwrap();
    let before = w.heads(&copy);
    let out = w.run(&copy.join("src"), &["save"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/root-mismatch]"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains("--root <dir> together with --store <dir>"),
        "{}",
        out.stderr
    );
    assert_eq!(w.heads(&copy), before, "a refused save moved a head");
    // An explicit root with a found store is still a guess: refused too.
    let out = w.run(
        &copy,
        &["save", "--root", copy.join("src").to_str().unwrap()],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/root-mismatch]"),
        "{}",
        out.stderr
    );
    // Stating both is the person taking responsibility for the pairing.
    let out = w.run(
        &copy,
        &[
            "save",
            "--root",
            copy.to_str().unwrap(),
            "--store",
            copy.join(".checkpoints").to_str().unwrap(),
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(&root_line(&copy)), "{}", out.stdout);
    // ...and after that the copy is the project of its store.
    let out = w.run(&copy.join("src"), &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.starts_with("nothing changed since"),
        "{}",
        out.stdout
    );
}

#[test]
fn h65_a_store_named_by_flag_alone_still_has_its_directory_confirmed() {
    let w = World::initialised_and_saved("storeflag");
    let elsewhere = w.home().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    // The store is named, the root is worked out from it (its parent), and
    // that is confirmed against the head: the project itself passes...
    let out = w.run(
        &elsewhere,
        &["save", "--store", w.store().to_str().unwrap()],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(&root_line(&w.proj())), "{}", out.stdout);
    // ...and a store not named .checkpoints says it cannot work the root out.
    let odd = w.home().join("odd-store");
    let status = Command::new("cp")
        .arg("-a")
        .arg(w.store())
        .arg(&odd)
        .status()
        .unwrap();
    assert!(status.success());
    let out = w.run(&elsewhere, &["save", "--store", odd.to_str().unwrap()]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/no-root]"),
        "{}",
        out.stderr
    );
}

// ------------------------------- H66: restore verbs keep their explicit root

#[test]
fn h66_restore_verbs_found_from_a_subdirectory_never_act_on_the_wrong_directory() {
    let w = World::initialised_and_saved("restore");
    fs::write(w.proj().join("README.md"), "changed after the save\n").unwrap();
    fs::write(w.proj().join("src/deep/new.txt"), "not in the checkpoint\n").unwrap();
    let deep = w.proj().join("src/deep");
    let snapshot = |dir: &Path| -> Vec<(String, String)> {
        let mut rows = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(here) = stack.pop() {
            for entry in fs::read_dir(&here).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() == ".checkpoints" {
                    continue;
                }
                if entry.file_type().unwrap().is_dir() {
                    stack.push(entry.path());
                } else {
                    rows.push((
                        entry.path().display().to_string(),
                        fs::read_to_string(entry.path()).unwrap_or_default(),
                    ));
                }
            }
        }
        rows.sort();
        rows
    };
    let before = snapshot(&w.proj());
    for args in [
        vec!["load", "main", "--yes"],
        vec!["restore-files", "main", "--yes"],
        vec!["take", "main", "--yes", "--", "README.md"],
    ] {
        let out = w.run(&deep, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("root-mismatch"),
            "{args:?}: {}",
            out.stderr
        );
        assert_eq!(snapshot(&w.proj()), before, "{args:?} changed files");
    }
    // The project root itself still restores, with the usual consent.
    fs::remove_file(w.proj().join("src/deep/new.txt")).unwrap();
    let out = w.run(&w.proj(), &["restore-files", "main", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(w.proj().join("README.md")).unwrap(),
        "the project\n"
    );
}

// -------------------- read-only comparisons default to the project, too

#[test]
fn diff_and_prove_from_a_subdirectory_compare_the_project_not_the_fragment() {
    let w = World::initialised_and_saved("compare");
    let deep = w.proj().join("src/deep");
    let diff = w.run(&deep, &["diff"]);
    assert_eq!(diff.code, 0, "{}{}", diff.stdout, diff.stderr);
    assert!(
        diff.stdout.contains(&format!(
            "your working tree at {}
",
            w.proj().display()
        )),
        "{}",
        diff.stdout
    );
    assert!(
        diff.stdout.contains("nothing differs between these two."),
        "{}",
        diff.stdout
    );
    assert!(!diff.stdout.contains("DIFFERENT ROOT"), "{}", diff.stdout);
    let prove = w.run(&deep, &["prove"]);
    assert_eq!(prove.code, 0, "{}{}", prove.stdout, prove.stderr);
    assert!(
        prove
            .stdout
            .contains("3 file(s) already identical, 0 different, 0 not there"),
        "{}",
        prove.stdout
    );
    // Stating a root still means that root.
    let diff = w.run(&deep, &["diff", "--root", "."]);
    assert!(diff.stdout.contains("DIFFERENT ROOT"), "{}", diff.stdout);
}

// ------------- H65: a first save has no head to compare with, and is still checked

#[test]
fn h65_a_first_save_of_another_directory_is_unconfirmed_and_stamps_nothing() {
    let w = World::new("first");
    assert_eq!(w.run(&w.proj(), &["init", "--project", "demo"]).code, 0);
    let other = w.home().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(
        other.join("o.txt"),
        "not this project
",
    )
    .unwrap();
    let out = w.run(
        &w.proj().join("src"),
        &["save", "--root", other.to_str().unwrap()],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/root-unconfirmed]"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains("--root <dir> together with --store <dir>"),
        "{}",
        out.stderr
    );
    assert!(
        w.heads(&w.proj()).contains("\"heads\": []"),
        "a refused first save made a head"
    );
    // The store's own project directory is confirmed by where the store is.
    let ok = w.run(&w.proj().join("src"), &["save"]);
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    // Stating both is the person's own responsibility.
    let w2 = World::new("first-stated");
    assert_eq!(w2.run(&w2.proj(), &["init", "--project", "demo"]).code, 0);
    let other2 = w2.home().join("other");
    fs::create_dir_all(&other2).unwrap();
    let out = w2.run(
        &w2.proj(),
        &[
            "save",
            "--root",
            other2.to_str().unwrap(),
            "--store",
            w2.store().to_str().unwrap(),
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}
