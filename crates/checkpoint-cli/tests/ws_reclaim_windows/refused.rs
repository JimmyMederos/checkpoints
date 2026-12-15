//! What a removal could only refuse when it meets it, half way through,
//! refuses in the plan.

use super::bindlink::bind_or_skip;
use super::holder::ForeignPoint;
use super::*;

/// A folder that tells `a` from `A`, at any depth, with or without a rescue.
#[test]
fn a_case_sensitive_folder_anywhere_is_refused() {
    for folder in ["notes/deep", "build/sub"] {
        let w = World::new("refused-case");
        let exact = w.at(&format!("{folder}/exact"));
        std::fs::create_dir(&exact).unwrap();
        run(
            "fsutil",
            &[&"file", &"setCaseSensitiveInfo", &exact, &"enable"],
        );
        std::fs::write(exact.join("a.txt"), "small\n").unwrap();
        std::fs::write(exact.join("A.txt"), "large\n").unwrap();
        let plan = w.refused_by_plan("fs/case-sensitive-directory", 1);
        let message = text(blocker(&plan, "fs/case-sensitive-directory"), &["message"]);
        assert!(message.contains(&format!("{folder}/exact")), "{message}");
    }
}

/// A reparse point that is no link: a cloud file's placeholder, or whatever
/// made this one. It stays whole, wherever it is, and the tree with it. In the
/// part that is saved the save refuses it first, as it refuses every link.
#[test]
fn a_foreign_reparse_point_anywhere_is_refused() {
    for entry in ["build/sub/lib.o", "build/sub", "notes/deep/er/more.md"] {
        let w = World::new("refused-tag");
        if w.at(entry).is_dir() {
            std::fs::remove_file(w.at(entry).join("lib.o")).unwrap();
        }
        let point = ForeignPoint::set(&w.at(entry));
        if entry.starts_with("notes") {
            let before = everything(&w.tree);
            for flag in ["--dry-run", "--yes"] {
                let out = w.reclaim(&[flag, "--json"]);
                assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
                let refusal = json(&out);
                assert_eq!(text(&refusal, &["code"]), "fs/link-unsupported");
                assert!(text(&refusal, &["message"]).contains(entry));
            }
            w.untouched(&before);
            continue;
        }
        let plan = w.refused_by_plan("fs/reparse-point-refused", 1);
        let message = text(blocker(&plan, "fs/reparse-point-refused"), &["message"]);
        assert!(message.contains(entry), "{message}");
        drop(point);
    }
}

/// A junction, or a symbolic link, in the part that would be saved: no
/// checkpoint can hold it, so nothing is deleted.
#[test]
fn a_link_in_the_part_that_is_saved_is_refused() {
    let w = World::new("refused-link");
    let outside = w.sb.0.join("outside");
    write(&outside, "keep.txt", "not the workspace's\n");
    let before_outside = everything(&outside);
    ws_sandbox::link_dir(&outside, &w.at("notes/away"));
    let before = everything(&w.tree);
    for flag in ["--dry-run", "--yes"] {
        let out = w.reclaim(&[flag, "--json"]);
        assert_ne!(out.code, 0, "{flag}: {}{}", out.stdout, out.stderr);
        assert!(out.stdout.contains("notes/away"), "{flag}: {}", out.stdout);
        w.untouched(&before);
    }
    same(&everything(&outside), &before_outside);
}

/// A bind link shows another folder's files under the tree's own paths, and a
/// delete through it deletes those. Refused at any depth, for a file too, and
/// over the tree itself.
#[test]
fn a_bind_link_is_refused_and_what_it_shows_is_untouched() {
    for (place, file) in [
        ("notes/deep", false),
        ("build/sub", false),
        ("build/out.bin", true),
        ("notes/todo.md", true),
        ("", false),
    ] {
        let w = World::new("refused-bind");
        let outside = w.sb.0.join("outside");
        write(&outside, "keep.txt", "not the workspace's\n");
        write(&outside, "below/keep.txt", "nor this\n");
        let before_outside = everything(&outside);
        let before = everything(&w.tree);
        let backing = if file {
            outside.join("keep.txt")
        } else {
            outside.clone()
        };
        let Some(link) = bind_or_skip(&w.at(place), &backing, false) else {
            return;
        };
        for flag in ["--dry-run", "--yes"] {
            let out = w.reclaim(&[flag, "--json"]);
            eprintln!("{place:?} {flag}: exit {} {}", out.code, out.stderr.trim());
            assert_ne!(out.code, 0, "{place:?}: {}{}", out.stdout, out.stderr);
        }
        same(&everything(&outside), &before_outside);
        drop(link);
        w.untouched(&before);
        assert!(w.sb.head(&w.id).is_none(), "{place:?}: it was saved");
        same(&everything(&outside), &before_outside);
    }
}

/// `.ckpt-trash` that is there already and that others may use: somebody could
/// put a folder in the tree's place there. Not used, not repaired, not removed.
#[test]
fn a_trash_folder_that_is_not_private_is_refused_and_left_alone() {
    let w = World::new("refused-trash");
    let trash = w.trash();
    for holds in [false, true] {
        let _ = std::fs::create_dir(&trash);
        if holds {
            write(&trash, "somebody/else.txt", "not ckpt's\n");
        }
        let access = run("icacls", &[&trash]);
        let contents = everything(&trash);
        let before = everything(&w.tree);
        for flag in ["--dry-run", "--yes"] {
            let out = w.reclaim(&[flag, "--json"]);
            assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
            assert!(
                out.stdout.contains("fs/private-dir-changed")
                    && out.stdout.contains("not as private as ckpt makes it"),
                "{}",
                out.stdout
            );
        }
        same(&everything(&w.tree), &before);
        assert_eq!(w.state(), "ready");
        assert!(w.sb.head(&w.id).is_none(), "it was saved");
        same(&everything(&trash), &contents);
        assert_eq!(run("icacls", &[&trash]), access);
    }
    // The advice: look, then rename it away, and it goes through.
    std::fs::rename(&trash, w.sb.0.join("looked-at")).unwrap();
    w.finishes(&everything(&w.tree));
}

/// A record of a state that only ckpt on Linux makes, in a store that came
/// from there: said so, and no verb advised that this build refuses.
#[test]
fn a_record_that_only_linux_can_go_on_with_says_so() {
    let w = World::new("refused-elsewhere");
    let before = everything(&w.tree);
    let path = w.sb.store().join("workspaces");
    let path = path.join(format!("{}.json", w.id));
    let ready = std::fs::read_to_string(&path).unwrap();
    for (state, code) in [
        ("quarantined", "ws/quarantined"),
        ("held", "ws/stale-held"),
        ("recycling", "ws/recycling"),
        ("recycled", "ws/recycled"),
        ("restoring", "ws/restoring"),
    ] {
        let record = ready.replace(r#""state":"ready""#, &format!(r#""state":"{state}""#));
        assert_ne!(record, ready);
        std::fs::write(&path, record).unwrap();
        let listed = w.sb.ckpt(&["ws", "list", "--all"]);
        assert_eq!(
            listed.code, 0,
            "{state}: {}{}",
            listed.stdout, listed.stderr
        );
        let refused = w.reclaim(&["--yes"]);
        assert_eq!(refused.code, 1, "{state}: {}", refused.stdout);
        assert!(refused.stderr.contains(code), "{state}: {}", refused.stderr);
        for said in [&listed.stdout, &refused.stderr] {
            assert!(said.contains("only ckpt on Linux"), "{state}: {said}");
            for verb in ["--move-back", "ws restore", "--stale", "--abandon"] {
                assert!(!said.contains(verb), "{state}: {said}");
            }
        }
    }
    std::fs::write(&path, ready).unwrap();
    w.untouched(&before);
}

/// What Windows does not do yet is refused as that, before anything is read,
/// and changes nothing.
#[test]
fn the_other_ways_to_reclaim_are_still_refused() {
    let w = World::new("refused-verbs");
    let before = everything(&w.tree);
    for args in [
        &["ws", "reclaim", "--stale"][..],
        &["ws", "reclaim", "--stale", "--yes"],
        &["ws", "reclaim", "--stale", "--dry-run"],
        &["ws", "reclaim", "alpha", "--move-back"],
        &["ws", "reclaim", "alpha", "--move-back", "--yes"],
        &["ws", "reclaim", "alpha", "--yes", "--sudo-scan"],
        &["ws", "reclaim", "alpha", "--yes", "--grace", "0s"],
        &["ws", "reclaim", "alpha", "--yes", "--idle", "0s"],
        &["ws", "reclaim", "alpha", "--purge-only", "--yes"],
        &["ws", "restore", "alpha", "--yes"],
        &["ws", "new", "beta", "--recycle"],
        &["ws", "save", "alpha"],
        &["ws", "adopt", "."],
        &["ws", "run", "alpha", "--", "cmd"],
    ] {
        let out = w.sb.ckpt(args);
        assert_ne!(out.code, 0, "{args:?}: {}", out.stdout);
        assert!(
            out.stderr.contains("cli/unsupported-on-windows"),
            "{args:?}: {}",
            out.stderr
        );
    }
    w.untouched(&before);
}
