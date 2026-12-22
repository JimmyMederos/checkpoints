//! A linked Git worktree inside the project (`.claude/worktrees/x`) is another
//! checkout: a save leaves it out and says so, and nothing that restores
//! writes, deletes or reads there.

use super::*;

const W1: &str = ".claude/worktrees/w1";

impl World {
    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(self.at(""))
            .env("HOME", self.base.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A repository with `a.txt` and `src/b.txt` committed and saved on
    /// `main`, before any worktree.
    fn repository(tag: &str) -> World {
        let world = World::saved(tag, &[("a.txt", "a\n"), ("src/b.txt", "b\n")]);
        world.git(&["init", "-q", "-b", "main"]);
        world.git(&["add", "a.txt", "src"]);
        world.git(&["commit", "-q", "-m", "one"]);
        world
    }

    /// `git worktree add`, with a file in it that only its own agent has.
    fn add_worktree(&self) {
        self.git(&["worktree", "add", "-q", W1]);
        self.write(&format!("{W1}/unsaved.txt"), "another agent's work\n");
    }

    /// A repository whose `old` checkpoint holds the files of a worktree at
    /// `W1`, as saves did before they left worktrees out. `W1` is not there.
    fn with_an_old_checkpoint(tag: &str) -> World {
        let world = World::repository(tag);
        world.write(&format!("{W1}/a.txt"), "as saved\n");
        world.write(&format!("{W1}/gone.txt"), "as saved\n");
        world.ok(&["save", "-m", "holds a worktree"]);
        world.ok(&["fork", "main", "old", "--yes"]);
        std::fs::remove_dir_all(world.at(".claude")).unwrap();
        world
    }

    fn assert_worktree_untouched(&self, after: &str) {
        let read = |name: &str| self.read(&format!("{W1}/{name}"));
        assert_eq!(read("a.txt"), "a\n", "{after}");
        assert_eq!(read("src/b.txt"), "b\n", "{after}");
        assert_eq!(read("unsaved.txt"), "another agent's work\n", "{after}");
        assert!(!self.at(&format!("{W1}/gone.txt")).exists(), "{after}");
        assert!(self.at(&format!("{W1}/.git")).is_file(), "{after}");
    }
}

/// Does the checkpoint `main` names hold `path`?
fn holds(world: &World, path: &str) -> bool {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let to = world
        .base
        .join(format!("home/held-{}", NEXT.fetch_add(1, Ordering::SeqCst)));
    world.ok(&["materialize", "main", to.to_str().unwrap()]);
    to.join(path).exists()
}

#[test]
fn a_save_leaves_nested_worktrees_out_and_says_so_once() {
    let world = World::repository("nested-save");
    // A repository of its own, for a clone and a submodule: both are content.
    let lib = world.base.join("home/lib");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(lib.join("c.txt"), "c\n").unwrap();
    let lib = lib.to_str().unwrap();
    world.git(&["-C", lib, "init", "-q", "-b", "main"]);
    world.git(&["-C", lib, "add", "."]);
    world.git(&["-C", lib, "commit", "-q", "-m", "lib"]);
    world.git(&["clone", "-q", lib, "vendor/clone"]);
    world.git(&["submodule", "--quiet", "add", lib, "vendor/sub"]);
    assert!(world.at("vendor/sub/.git").is_file());
    world.add_worktree();
    world.git(&["worktree", "add", "-q", ".claude/worktrees/w2"]);

    let out = world.ok(&["save", "-m", "two"]);
    let lines: Vec<&str> = out
        .stdout
        .lines()
        .filter(|line| line.contains("worktree"))
        .collect();
    let [line] = lines[..] else {
        panic!("one line: {}", out.text());
    };
    for part in ["2 nested", W1, "ckpt ws adopt", "ckpt ws save"] {
        assert!(line.contains(part), "{line}");
    }
    assert!(!holds(&world, ".claude"));
    for path in ["a.txt", "vendor/clone/c.txt", "vendor/sub/c.txt"] {
        assert!(holds(&world, path), "{path}");
    }

    world.write("a.txt", "changed\n");
    let out = world.ok(&["save", "-m", "three", "--json"]);
    let doc = out.doc();
    let notice = find(&doc, "notices")
        .and_then(JsonValue::as_array)
        .and_then(|rows| {
            rows.iter().find(|row| {
                find(row, "code").and_then(JsonValue::as_str)
                    == Some("files/nested-worktree-skipped")
            })
        })
        .unwrap_or_else(|| panic!("{}", out.text()));
    assert_eq!(
        find(notice, "total_skipped").and_then(JsonValue::as_int),
        Some(2)
    );
    assert!(format!("{notice:?}").contains(W1), "{notice:?}");

    // The advice works: the worktree is a workspace with its own saves.
    world.ok(&["ws", "adopt", W1]);
    let own = world.ok(&["ws", "save", W1]);
    assert!(!own.stdout.contains("not saved here"), "{}", own.text());
}

#[test]
fn a_load_never_deletes_what_another_agent_has_in_a_nested_worktree() {
    let world = World::repository("nested-load");
    world.add_worktree();
    world.write("extra.txt", "mine\n");
    let out = world.ok(&["load", "main", "--yes", "--confirm-unusual"]);
    assert!(!world.at("extra.txt").exists(), "{}", out.text());
    world.assert_worktree_untouched(&out.text());
    world.ok(&["undo"]);
    world.assert_worktree_untouched("undo");
}

/// Every verb that restores, given a checkpoint that holds files where a
/// worktree is now: none of them is written, and the answer names them.
#[test]
fn an_old_checkpoint_leaves_the_worktree_that_is_there_now_alone() {
    let world = World::with_an_old_checkpoint("nested-old");
    world.add_worktree();
    world.write("a.txt", "changed\n");

    let says = |out: &Out| {
        assert!(
            out.stdout
                .contains(&format!("left alone: {W1} is a Git worktree"))
                && out.stdout.contains(&format!("{W1}/gone.txt")),
            "{}",
            out.text()
        );
        world.assert_worktree_untouched(&out.text());
    };
    says(&world.ok(&["load", "old", "--dry-run"]));
    let asked = world.run(&["load", "old"]);
    assert_eq!(asked.code, 1, "{}", asked.text());
    says(&asked);
    let take = |path: &str| world.ok(&["take", "old", "--yes", "--", path]);
    says(&take(".claude"));
    take(&format!("{W1}/gone.txt"));
    world.assert_worktree_untouched("take of a path in it");
    says(&world.ok(&["restore-files", "old", "--root", ".", "--yes"]));
    assert_eq!(world.read("a.txt"), "a\n");

    let diff = world.ok(&["diff", "old"]);
    assert!(
        diff.stdout.contains("0 file(s) differ") && diff.stdout.contains("2 unchanged"),
        "{}",
        diff.text()
    );
    assert!(
        diff.stdout
            .contains("2 path(s) this checkpoint holds there"),
        "{}",
        diff.text()
    );

    world.write("a.txt", "changed\n");
    let out = world.ok(&["load", "old", "--yes", "--json"]);
    assert!(
        out.stdout.contains(&format!("nested-git-worktree:{W1}")),
        "{}",
        out.text()
    );
    says(&world.ok(&["load", "old", "--yes"]));
    assert_eq!(world.read("a.txt"), "a\n");
}

/// A load that stopped part way, and a worktree added before it is resolved:
/// neither answer touches it.
#[test]
fn resolving_a_stopped_load_leaves_a_worktree_added_since_alone() {
    for answer in ["--abort", "--continue"] {
        let world = World::with_an_old_checkpoint("nested-resolve");
        world.write("a.txt", "changed\n");
        let stopped = Command::new(env!("CARGO_BIN_EXE_ckpt"))
            .current_dir(world.at(""))
            .args(["load", "old", "--yes"])
            .env("HOME", world.base.join("home"))
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", "restore:deletes-done-writes-pending")
            .output()
            .unwrap();
        assert!(!stopped.status.success());
        world.add_worktree();
        let out = world.ok(&["load", answer, "--yes"]);
        world.assert_worktree_untouched(&out.text());
        let a = if answer == "--abort" {
            "changed\n"
        } else {
            "a\n"
        };
        assert_eq!(world.read("a.txt"), a, "{}", out.text());
        world.ok(&["save", "-m", "resolved"]);
    }
}

/// With no worktree there, the paths are ordinary files again: there is
/// nothing in the way, and the checkpoint does not say what they were.
#[test]
fn an_old_checkpoint_restores_the_files_of_a_worktree_that_is_gone() {
    let world = World::with_an_old_checkpoint("nested-gone");
    world.ok(&["load", "old", "--yes"]);
    assert_eq!(world.read(&format!("{W1}/gone.txt")), "as saved\n");
}

/// The checkpoint holds a FILE where the directory above the worktree is.
#[test]
fn a_file_is_not_written_over_the_directory_that_holds_a_worktree() {
    let world = World::repository("nested-above");
    world.write(".claude", "a file then\n");
    world.ok(&["save", "-m", "file"]);
    std::fs::remove_file(world.at(".claude")).unwrap();
    world.add_worktree();
    let out = world.ok(&["load", "main", "--yes"]);
    assert!(
        out.stdout.contains(&format!("left alone: {W1}")),
        "{}",
        out.text()
    );
    world.assert_worktree_untouched(&out.text());
}

/// A `.git` that says nothing Git writes: a save still holds the files, and a
/// load leaves them all as they are.
#[test]
fn a_directory_that_may_be_a_worktree_is_saved_but_never_restored_over() {
    for how in ["odd", "unreadable", "link"] {
        let world = World::repository(&format!("nested-{how}"));
        world.write("odd/kept.txt", "saved\n");
        match how {
            "link" => std::os::unix::fs::symlink("nowhere", world.at("odd/.git")).unwrap(),
            _ => world.write("odd/.git", "not a git file\n"),
        }
        if how == "unreadable" {
            world.write("odd/.git", "gitdir: ../.git/modules/odd\n");
            let none = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(world.at("odd/.git"), none).unwrap();
        }
        world.ok(&["save", "-m", "odd"]);
        assert!(holds(&world, "odd/kept.txt"), "{how}");
        world.write("odd/kept.txt", "edited\n");
        world.write("odd/new.txt", "new\n");
        world.write("a.txt", "changed\n");
        // `diff` compares what a load would touch, and says what it left out.
        let diff = world.ok(&["diff", "main", "--json"]);
        assert_eq!(
            find(&diff.doc(), "files_differing"),
            Some(&JsonValue::Int(1)),
            "{how}\n{}",
            diff.text()
        );
        assert!(!diff.stdout.contains("odd/new.txt"), "{}", diff.text());
        let diff = world.ok(&["diff", "main"]);
        assert!(
            diff.text().contains("odd is a Git worktree"),
            "{}",
            diff.text()
        );
        let out = world.ok(&["load", "main", "--yes"]);
        assert_eq!(world.read("a.txt"), "a\n", "{how}");
        assert_eq!(world.read("odd/kept.txt"), "edited\n", "{}", out.text());
        assert_eq!(world.read("odd/new.txt"), "new\n", "{}", out.text());
        assert!(out.stdout.contains("left alone: odd "), "{}", out.text());
    }
}
