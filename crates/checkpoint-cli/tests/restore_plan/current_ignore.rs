//! What the `.ckptignore` in the directory names NOW is not a restore's
//! business either, also when the checkpoint was made before the file named
//! it: `save` never kept it, so nothing brings it back once it is deleted.

use super::*;

/// `old` is from before `.ckptignore`; `main` was saved with it.
const NAMES: &str = ".env\ntarget/\n";

impl World {
    /// `old` holds `files`. Then `.ckptignore` got `rules`, `.env` and
    /// `target/` appeared, `a.txt` changed, and `main` was saved again.
    fn outgrown(tag: &str, files: &[(&str, &str)], rules: &str) -> World {
        let world = World::saved(tag, files);
        world.ok(&["fork", "main", "old", "--yes"]);
        world.write(".ckptignore", rules);
        world.write(".env", "TOKEN=mine");
        world.write("target/debug/app", "built");
        world.write("a.txt", "newer");
        world.ok(&["save", "-m", "ignores .env"]);
        world
    }

    pub(super) fn crash(&self, seam: &str, args: &[&str]) {
        let stopped = Command::new(env!("CARGO_BIN_EXE_ckpt"))
            .current_dir(self.at(""))
            .args(args)
            .env("HOME", self.base.join("home"))
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam)
            .output()
            .unwrap();
        assert!(!stopped.status.success(), "{seam}: {stopped:?}");
        let blocked = self.run(&["save", "-m", "blocked"]);
        assert_ne!(blocked.code, 0, "{seam}: {}", blocked.text());
    }

    fn assert_mine_is_there(&self, after: &str) {
        assert_eq!(self.read(".env"), "TOKEN=mine", "{after}");
        assert_eq!(self.read("target/debug/app"), "built", "{after}");
    }

    /// Does the rescue of `out` hold `path`?
    fn rescue_holds(&self, out: &Out, path: &str) -> bool {
        let doc = out.doc();
        let head = find(&doc, "rescue_head")
            .and_then(JsonValue::as_str)
            .unwrap_or_else(|| panic!("a rescue head\n{}", out.text()));
        let to = self
            .base
            .join(format!("home/held-{head}-{}", path.replace('/', "-")));
        self.ok(&["materialize", head, to.to_str().unwrap()]);
        to.join(path).exists()
    }
}

fn count(out: &Out) -> Option<i64> {
    find(&out.doc(), "left_by_current_ignore").and_then(JsonValue::as_int)
}

/// How many paths each line about today's `.ckptignore` speaks of.
fn said(plan: &Out) -> Vec<String> {
    let start = "-- left alone: ";
    let end = " that a save here leaves out";
    plan.stdout
        .lines()
        .filter_map(|line| Some(line.strip_prefix(start)?.split_once(end)?.0.to_string()))
        .collect()
}

#[test]
fn what_the_current_ignore_file_names_survives_an_older_checkpoint() {
    for verb in ["load", "restore-files"] {
        let w = World::outgrown("outgrown", &[("a.txt", "a")], NAMES);
        w.write("extra.txt", "tracked, unsaved");
        // Not looked at: this would stop a walk that enters it.
        chmod(&w.at("target/debug"), 0o000);
        // The plan, asked for and shown because `--yes` is missing.
        for plan in [w.ok(&[verb, "old", "--dry-run"]), w.run(&[verb, "old"])] {
            assert_eq!(said(&plan), ["2 path(s)"], "{verb}\n{}", plan.text());
            assert!(!plan.stdout.contains(".env"), "{verb}\n{}", plan.text());
        }
        assert_eq!(count(&w.ok(&[verb, "old", "--dry-run", "--json"])), Some(2));

        let out = w.ok(&[verb, "old", "--yes", "--json"]);
        chmod(&w.at("target/debug"), 0o755);
        assert_eq!(count(&out), Some(2), "{verb}\n{}", out.text());
        assert_eq!(w.read("a.txt"), "a");
        assert!(!w.at("extra.txt").exists() && !w.at(".ckptignore").exists());
        w.assert_mine_is_there(verb);
        assert!(!w.rescue_holds(&out, ".env"), "{verb}");
        assert!(!w.rescue_holds(&out, "target"), "{verb}");

        w.ok(&[verb, "main", "--yes"]);
        assert_eq!(w.read(".ckptignore"), NAMES);
        w.assert_mine_is_there(verb);
    }
}

/// The rescue is judged by the same rules when it is loaded itself.
#[test]
fn loading_the_rescue_afterwards_leaves_it_alone_too() {
    let w = World::outgrown("outgrown-rescue", &[("a.txt", "a")], NAMES);
    let out = w.ok(&["load", "old", "--yes", "--json"]);
    let doc = out.doc();
    let rescue = find(&doc, "rescue_head").and_then(JsonValue::as_str);
    w.ok(&["load", rescue.unwrap(), "--yes"]);
    assert_eq!(w.read("a.txt"), "newer");
    assert_eq!(w.read(".ckptignore"), NAMES);
    w.assert_mine_is_there("the rescue");
}

/// The checkpoint has a file at that path: it is written, but the person said
/// that the one there is not ckpt's business, so `--yes` is not enough.
#[test]
fn replacing_what_the_current_ignore_file_names_asks_twice() {
    for verb in ["load", "restore-files", "take"] {
        let files = [("a.txt", "a"), (".env", "TOKEN=old")];
        let w = World::outgrown("replaces", &files, NAMES);
        let run = |flags: &[&str]| {
            let mut args = vec![verb, "old"];
            args.extend(flags);
            if verb == "take" {
                args.extend(["--", ".env"]);
            }
            w.run(&args)
        };
        let plan = run(&["--dry-run"]);
        assert!(
            plan.stdout.contains("!! UNUSUAL: ") && plan.stdout.contains(".env (\".env\")"),
            "{verb}\n{}",
            plan.text()
        );
        let refused = run(&["--yes"]);
        assert_eq!(refused.code, 1, "{verb}\n{}", refused.text());
        for part in ["restore/unusual-delete-set", "--confirm-unusual", ".env"] {
            assert!(refused.stderr.contains(part), "{verb}\n{}", refused.text());
        }
        w.assert_mine_is_there(verb);
        assert_eq!(w.read("a.txt"), "newer", "nothing was changed");

        let out = run(&["--yes", "--confirm-unusual", "--json"]);
        assert_eq!(out.code, 0, "{verb}\n{}", out.text());
        assert_eq!(w.read(".env"), "TOKEN=old", "{verb}");
        assert_eq!(w.read("target/debug/app"), "built", "{verb}");
        assert_eq!(w.rescued(&out, ".env"), "TOKEN=mine", "{verb}");
        assert!(!w.rescue_holds(&out, "target"), "{verb}");
    }
}

/// Nothing is lost where the bytes are the same: only the mode is set, and
/// the rescue has the old one.
#[test]
fn an_unchanged_file_the_current_ignore_file_names_does_not_ask_twice() {
    let files = [("a.txt", "a"), (".env", "TOKEN=mine")];
    let w = World::outgrown("same", &files, NAMES);
    chmod(&w.at(".env"), 0o600);
    let out = w.ok(&["load", "old", "--yes", "--json"]);
    assert_ne!(mode(&w.at(".env")), 0o600, "{}", out.text());
    let doc = out.doc();
    let rescue = find(&doc, "rescue_head").and_then(JsonValue::as_str);
    w.ok(&["load", rescue.unwrap(), "--yes"]);
    assert_eq!(mode(&w.at(".env")), 0o600);
}

/// The checkpoint needs a directory where the ignored file is.
#[test]
fn a_file_in_the_way_is_rescued_and_asks_twice() {
    let w = World::saved("in-the-way", &[("a.txt", "a"), ("conf/x", "x")]);
    w.ok(&["fork", "main", "old", "--yes"]);
    std::fs::remove_dir_all(w.at("conf")).unwrap();
    w.write("conf", "mine");
    w.write(".ckptignore", "/conf\n");
    w.ok(&["save", "-m", "conf is a file"]);
    for verb in ["load", "restore-files"] {
        let refused = w.run(&[verb, "old", "--yes"]);
        assert_eq!(refused.code, 1, "{}", refused.text());
        assert!(refused.stderr.contains("conf"), "{}", refused.text());
        assert_eq!(w.read("conf"), "mine");
    }
    let out = w.ok(&["load", "old", "--yes", "--confirm-unusual", "--json"]);
    assert_eq!(w.read("conf/x"), "x");
    assert_eq!(w.rescued(&out, "conf"), "mine");
}

/// The checkpoint has a file where the ignored directory is: never a tree
/// for a file, confirmed or not.
#[test]
fn an_ignored_directory_is_not_removed_for_a_file() {
    let w = World::outgrown("tree", &[("a.txt", "a"), ("notes", "n")], "/notes\n");
    std::fs::remove_file(w.at("notes")).unwrap();
    w.write("notes/mine.txt", "mine");
    for verb in ["load", "restore-files"] {
        let refused = w.run(&[verb, "old", "--yes", "--confirm-unusual"]);
        assert_eq!(refused.code, 1, "{}", refused.text());
        assert_eq!(w.read("notes/mine.txt"), "mine");
        assert_eq!(w.read("a.txt"), "newer", "nothing was changed");
    }
}

/// What the rescue cannot hold is not replaced, confirmed or not.
#[test]
fn an_ignored_file_the_rescue_cannot_read_is_not_replaced() {
    let files = [("a.txt", "a"), (".env", "TOKEN=old")];
    let w = World::outgrown("unheld", &files, NAMES);
    chmod(&w.at(".env"), 0o000);
    let refused = w.run(&["load", "old", "--yes", "--confirm-unusual"]);
    chmod(&w.at(".env"), 0o600);
    assert_eq!(refused.code, 1, "{}", refused.text());
    w.assert_mine_is_there(&refused.text());
    assert_eq!(w.read("a.txt"), "newer", "nothing was changed");
}

#[test]
fn a_take_leaves_or_asks_by_the_same_rule() {
    let files = [("a.txt", "a"), ("conf/shared", "s")];
    let w = World::outgrown("take", &files, "/conf/local\n");
    w.write("conf/local", "mine");
    w.write("conf/shared", "edited");
    let plan = w.ok(&["take", "old", "--dry-run", "--", "conf"]);
    assert_eq!(said(&plan), ["1 path(s)"], "{}", plan.text());
    let out = w.ok(&["take", "old", "--yes", "--json", "--", "conf"]);
    assert_eq!(count(&out), Some(1), "{}", out.text());
    assert_eq!(w.read("conf/shared"), "s");
    assert_eq!(w.read("conf/local"), "mine");
    assert!(!w.rescue_holds(&out, "conf/local"));
}

/// A stopped load may have removed `.ckptignore` already. Both answers still
/// go by what it named when the load began.
#[test]
fn a_stopped_load_is_resolved_by_the_rules_it_began_with() {
    for seam in [
        "restore:rescued-nothing-deleted",
        "restore:deletes-done-writes-pending",
        "restore:writes-done-husks-pending",
    ] {
        for (answer, a) in [("--continue", "a"), ("--abort", "newer")] {
            for verb in ["load", "restore-files"] {
                let w = World::outgrown("stopped", &[("a.txt", "a")], NAMES);
                w.crash(seam, &[verb, "old", "--yes"]);
                let gone = seam != "restore:rescued-nothing-deleted";
                assert_eq!(!w.at(".ckptignore").exists(), gone, "{seam}");
                let out = w.ok(&[verb, answer, "--yes"]);
                assert_eq!(w.read("a.txt"), a, "{seam} {answer}\n{}", out.text());
                assert_eq!(w.at(".ckptignore").exists(), answer == "--abort");
                w.assert_mine_is_there(&out.text());
                // The next restore is an ordinary one: the record is closed.
                w.ok(&["load", "main", "--yes"]);
                w.assert_mine_is_there("load main");
            }
        }
    }
}

/// The file the stopped load replaced comes back, and is asked about again.
#[test]
fn a_stopped_load_that_replaced_an_ignored_file_puts_it_back() {
    let files = [("a.txt", "a"), (".env", "TOKEN=old")];
    let w = World::outgrown("stopped-held", &files, NAMES);
    w.crash(
        "restore:writes-done-husks-pending",
        &["load", "old", "--yes", "--confirm-unusual"],
    );
    assert_eq!(w.read(".env"), "TOKEN=old");
    let refused = w.run(&["load", "--abort", "--yes"]);
    assert_eq!(refused.code, 1, "{}", refused.text());
    assert!(refused.stderr.contains(".env"), "{}", refused.text());
    let out = w.ok(&["load", "--abort", "--yes", "--confirm-unusual"]);
    w.assert_mine_is_there(&out.text());
    assert_eq!(w.read("a.txt"), "newer");
}

/// Rules that cannot be read name nobody knows what: nothing is changed.
#[test]
fn an_unreadable_current_ignore_file_changes_nothing() {
    let w = World::outgrown("unreadable-rules", &[("a.txt", "a")], NAMES);
    let refuse = |why: &str| {
        for args in [
            &["load", "old", "--yes", "--confirm-unusual"][..],
            &["restore-files", "old", "--yes", "--confirm-unusual"],
            &["take", "old", "--yes", "--confirm-unusual", "--", "a.txt"],
            &["load", "old", "--dry-run"],
        ] {
            let refused = w.run(args);
            assert_eq!(refused.code, 1, "{why} {args:?}\n{}", refused.text());
            for part in ["restore/ignore-unreadable", ".ckptignore"] {
                assert!(refused.stderr.contains(part), "{why}\n{}", refused.text());
            }
            assert_eq!(w.read("a.txt"), "newer", "{why} {args:?}");
            w.assert_mine_is_there(why);
        }
    };
    let rules = w.at(".ckptignore");
    chmod(&rules, 0o000);
    refuse("mode 000");
    chmod(&rules, 0o644);
    // What `echo .env > .ckptignore` writes in Windows PowerShell.
    let utf16: Vec<u8> = "\u{feff}.env\r\ntarget/\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    std::fs::write(&rules, &utf16).unwrap();
    refuse("UTF-16");
    std::fs::write(&rules, &utf16[2..]).unwrap();
    refuse("UTF-16 without BOM");
    std::fs::remove_file(&rules).unwrap();
    std::fs::create_dir(&rules).unwrap();
    refuse("a directory");
    std::fs::remove_dir(&rules).unwrap();
    std::os::unix::fs::symlink("a.txt", &rules).unwrap();
    refuse("a link");
}

/// `*` names everything: nothing is deleted, nothing is replaced unasked, and
/// the plan says why.
#[test]
fn a_current_ignore_file_that_names_everything_is_understandable() {
    let files = [("a.txt", "a"), ("gone.txt", "g")];
    let w = World::outgrown("everything", &files, "*\n");
    w.write("extra.txt", "mine");
    std::fs::remove_file(w.at("gone.txt")).unwrap();
    let plan = w.ok(&["load", "old", "--dry-run"]);
    for part in [
        "DELETE 0 file(s)",
        "path(s) that a save here leaves out",
        "a.txt (\"*\")",
    ] {
        assert!(plan.stdout.contains(part), "{part}\n{}", plan.text());
    }
    let refused = w.run(&["load", "old", "--yes"]);
    assert_eq!(refused.code, 1, "{}", refused.text());
    assert!(
        refused.stderr.contains("a.txt (\"*\")"),
        "{}",
        refused.text()
    );
    assert!(!w.at("gone.txt").exists());

    let out = w.ok(&["load", "old", "--yes", "--confirm-unusual", "--json"]);
    assert_eq!(w.read("a.txt"), "a");
    assert_eq!(w.read("gone.txt"), "g");
    assert_eq!(w.read("extra.txt"), "mine");
    assert_eq!(w.read(".ckptignore"), "*\n");
    w.assert_mine_is_there(&out.text());
    assert_eq!(w.rescued(&out, "a.txt"), "newer");
    assert!(!w.rescue_holds(&out, "extra.txt"));
}

/// Nothing to rescue, so an abort goes by the checkpoint and the record alone.
#[test]
fn an_abort_without_a_rescue_leaves_what_was_named_alone() {
    let w = World::saved("no-rescue", &[("a.txt", "a")]);
    std::fs::remove_file(w.at("a.txt")).unwrap();
    w.write(".ckptignore", "*\n");
    w.write(".env", "TOKEN=mine");
    w.crash(
        "restore:writes-done-husks-pending",
        &["restore-files", "main", "--yes"],
    );
    std::fs::remove_file(w.at(".ckptignore")).unwrap();
    let out = w.ok(&["restore-files", "--abort", "--yes"]);
    assert_eq!(w.read(".env"), "TOKEN=mine", "{}", out.text());
}

/// ckpt 0.1.1 does not know the recorded rules, so a stopped restore that has
/// them is of a type it refuses. A finished one is not: it stays in the store,
/// and must not lock older versions out.
#[test]
fn only_a_stopped_restore_with_recorded_rules_has_the_new_record_type() {
    let w = World::outgrown("record-type", &[("a.txt", "a")], NAMES);
    let record_type = || {
        let text = w.read(".checkpoints/restore/restore-intent.json");
        let record = parse_json(&text).unwrap();
        find(&record, "record_type")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string()
    };
    let seam = "restore:deletes-done-writes-pending";
    w.crash(seam, &["load", "old", "--yes"]);
    assert_eq!(record_type(), "checkpoint-restore-intent-v2");
    w.ok(&["load", "--continue", "--yes"]);
    assert_eq!(record_type(), "checkpoint-restore-intent");
    // `old` has no `.ckptignore`, so there are no rules to record now.
    w.crash(seam, &["load", "main", "--yes"]);
    assert_eq!(record_type(), "checkpoint-restore-intent");
    w.ok(&["load", "--continue", "--yes"]);
    w.assert_mine_is_there("the end");
}

/// The stopped load put `conf/x` where the ignored file `conf` was. An abort
/// takes that away again, and only that: with anything else in `conf` it
/// refuses and changes nothing.
#[test]
fn an_abort_takes_away_what_the_load_wrote_where_an_ignored_file_was() {
    let stopped = |tag: &str| {
        let w = World::saved(tag, &[("a.txt", "a"), ("conf/x", "x"), ("conf/d/y", "y")]);
        w.ok(&["fork", "main", "old", "--yes"]);
        std::fs::remove_dir_all(w.at("conf")).unwrap();
        w.write("conf", "mine");
        w.write(".ckptignore", "/conf\n");
        w.ok(&["save", "-m", "conf is a file"]);
        w.crash(
            "restore:writes-done-husks-pending",
            &["load", "old", "--yes", "--confirm-unusual"],
        );
        assert_eq!(w.read("conf/d/y"), "y");
        w
    };
    let abort = ["load", "--abort", "--yes", "--confirm-unusual"];

    let w = stopped("abort-dir");
    w.ok(&abort);
    assert_eq!(w.read("conf"), "mine");
    assert_eq!(w.read(".ckptignore"), "/conf\n");

    for (path, text) in [
        ("conf/mine", "new"),
        ("conf/x", "edited"),
        ("conf/d/y", "Y"),
    ] {
        let w = stopped("abort-dir-changed");
        w.write(path, text);
        let refused = w.run(&abort);
        assert_eq!(refused.code, 1, "{path}\n{}", refused.text());
        assert!(
            refused.stderr.contains("restore/directory-in-the-way"),
            "{path}\n{}",
            refused.text()
        );
        assert_eq!(w.read(path), text);
        assert!(w.at("conf/x").exists() && w.at("conf/d/y").exists());
        std::fs::remove_dir_all(w.at("conf")).unwrap();
        w.ok(&abort);
        assert_eq!(w.read("conf"), "mine", "the way out");
    }
}

/// An ignored file that was there before, with the bytes the checkpoint has,
/// is in no rescue. An abort does not take it for something the load wrote.
#[test]
fn an_abort_leaves_an_ignored_file_that_was_there_before() {
    let files = [("a.txt", "a"), (".env", "TOKEN=mine")];
    let w = World::outgrown("abort-same", &files, NAMES);
    w.crash(
        "restore:writes-done-husks-pending",
        &["load", "old", "--yes"],
    );
    let out = w.ok(&["load", "--abort", "--yes"]);
    w.assert_mine_is_there(&out.text());
    assert_eq!(w.read("a.txt"), "newer");
}
