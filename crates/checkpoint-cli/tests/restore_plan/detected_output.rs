//! Build output that `save` leaves out though no `.ckptignore` names it: a
//! restore of a checkpoint from before that leaves it alone as well, because
//! no save since holds it, and `diff` does not call it deleted.

use super::*;

const SEAM: &str = "restore:deletes-done-writes-pending";

impl World {
    /// `old` holds `target/debug/v1.o` only if `held`: Cargo's own files,
    /// which `target/` is known by, came later. `main` was saved after them.
    fn rebuilt(tag: &str, held: bool) -> World {
        let world = World::saved(tag, &[("a.txt", "a"), (".gitignore", "target/\n")]);
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(world.at(""))
            .status();
        assert!(git.unwrap().success());
        if held {
            world.write("target/debug/v1.o", "v1");
            world.ok(&["save", "-m", "all of it"]);
        }
        world.ok(&["fork", "main", "old", "--yes"]);
        let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# created by cargo.\n";
        world.write("target/CACHEDIR.TAG", tag);
        world.write("target/debug/v2.o", "v2");
        world.write("a.txt", "newer");
        let out = world.ok(&["save", "-m", "without target"]);
        assert!(out.stdout.contains("/target"), "{}", out.text());
        world
    }

    fn assert_output_is_there(&self, after: &str) {
        assert_eq!(self.read("target/debug/v2.o"), "v2", "{after}");
        assert!(self.at("target/CACHEDIR.TAG").exists(), "{after}");
    }
}

#[test]
fn detected_output_survives_a_checkpoint_from_before_it() {
    for verb in ["load", "restore-files"] {
        let w = World::rebuilt("rebuilt", false);
        let plan = w.ok(&[verb, "old", "--dry-run"]);
        assert!(plan.stdout.contains("left alone: 1 "), "{}", plan.text());
        let out = w.ok(&[verb, "old", "--yes"]);
        assert_eq!(w.read("a.txt"), "a");
        w.assert_output_is_there(&out.text());
        w.ok(&[verb, "main", "--yes"]);
        w.assert_output_is_there(verb);
    }
}

#[test]
fn replacing_detected_output_asks_twice() {
    for verb in ["load", "restore-files"] {
        let w = World::rebuilt("replaced", true);
        w.write("target/debug/v1.o", "rebuilt");
        let refused = w.run(&[verb, "old", "--yes"]);
        assert_eq!(refused.code, 1, "{}", refused.text());
        for part in ["--confirm-unusual", "target/debug/v1.o"] {
            assert!(refused.stderr.contains(part), "{}", refused.text());
        }
        assert_eq!(w.read("target/debug/v1.o"), "rebuilt");
        let out = w.ok(&[verb, "old", "--yes", "--confirm-unusual", "--json"]);
        assert_eq!(w.read("target/debug/v1.o"), "v1");
        assert_eq!(w.rescued(&out, "target/debug/v1.o"), "rebuilt");
        w.assert_output_is_there(verb);
    }
}

/// What detection goes by can be gone when the restore is taken up again.
#[test]
fn a_stopped_load_keeps_to_what_was_detected_when_it_began() {
    for answer in ["--continue", "--abort"] {
        let w = World::rebuilt("stopped-output", false);
        w.crash(SEAM, &["load", "old", "--yes"]);
        std::fs::remove_file(w.at("target/CACHEDIR.TAG")).unwrap();
        let out = w.ok(&["load", answer, "--yes"]);
        assert_eq!(w.read("target/debug/v2.o"), "v2", "{}", out.text());
    }
}

/// An empty `.ckptignore` says that `target/` is saved like anything else.
#[test]
fn an_empty_ignore_file_turns_that_off() {
    let w = World::rebuilt("all-of-it", false);
    w.write(".ckptignore", "");
    w.ok(&["save", "-m", "all of it"]);
    w.ok(&["load", "old", "--yes"]);
    assert!(!w.at("target/debug/v2.o").exists());
    w.ok(&["load", "main", "--yes"]);
    w.assert_output_is_there("load main");
}

/// The project's own `.ckptignore` is not asked about a folder that has nothing to
/// do with it.
#[test]
fn an_unrelated_folder_goes_by_what_is_detected_there() {
    let w = World::rebuilt("elsewhere", false);
    w.write(".ckptignore", "notes/\n");
    let to = w.base.join("home/other");
    for dir in ["notes", "target"] {
        std::fs::create_dir_all(to.join(dir)).unwrap();
    }
    std::fs::write(to.join("notes/x"), "x").unwrap();
    std::fs::write(to.join(".gitignore"), "target/\n").unwrap();
    std::fs::copy(w.at("target/CACHEDIR.TAG"), to.join("target/CACHEDIR.TAG")).unwrap();
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&to)
        .status();
    assert!(git.unwrap().success());
    chmod(&w.at(".ckptignore"), 0o000);
    let into = ["--root", to.to_str().unwrap(), "--accept-different-root"];
    let plan = w.run(&[&["restore-files", "old", "--dry-run"], &into[..]].concat());
    let bare = w.run(&[&["load"], &into[..]].concat());
    chmod(&w.at(".ckptignore"), 0o644);
    assert_eq!(plan.code, 0, "{}", plan.text());
    assert!(plan.stdout.contains("delete notes/x"), "{}", plan.text());
    assert!(!plan.stdout.contains("CACHEDIR.TAG"), "{}", plan.text());
    assert!(bare.stderr.contains("load/no-head"), "{}", bare.text());
}

#[test]
fn a_take_asks_twice_before_it_replaces_detected_output() {
    let w = World::rebuilt("taken", true);
    w.write("target/debug/v1.o", "rebuilt");
    let take = ["take", "old", "--yes", "--", "target/debug/v1.o"];
    let refused = w.run(&take);
    assert_eq!(refused.code, 1, "{}", refused.text());
    assert!(refused.stderr.contains("--confirm-unusual"));
    assert_eq!(w.read("target/debug/v1.o"), "rebuilt");
}

#[test]
fn what_was_built_since_the_load_stopped_stays_when_it_goes_on() {
    let w = World::rebuilt("built-since", false);
    std::fs::rename(w.at("target"), w.base.join("home/built")).unwrap();
    w.crash(SEAM, &["load", "old", "--yes"]);
    std::fs::rename(w.base.join("home/built"), w.at("target")).unwrap();
    let out = w.ok(&["load", "--continue", "--yes"]);
    assert_eq!(w.read("a.txt"), "a");
    w.assert_output_is_there(&out.text());
}
