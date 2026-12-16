//! The target and the folder above it, while the run was stopped and while it
//! runs.

use super::*;

const STAGED: &str = "ws-new:staged-before-publication";
const PLACING: &str = "ws-new:placing-before-rename";

/// Something lands at the target while the run is under way: it is kept, git
/// hears of nothing when it was early enough, and both ways out work.
#[test]
fn what_appears_at_the_target_meanwhile_is_kept() {
    for seam in [STAGED, PLACING] {
        for resumed in [false, true] {
            let w = World::new("place-appeared");
            if resumed {
                let out = w.ckpt_crash("ws-new:intent-recorded", &["ws", "new", "agent"]);
                assert!(out.stdout.contains("CRASH-POINT"), "{}", said(&out));
            }
            let args: &[&str] = match resumed {
                true => &["ws", "new", "agent", "--continue"],
                false => &["ws", "new", "agent"],
            };
            let theirs = w.slot("slot-01");
            let out = paused(&w, seam, args, || write(&theirs, "theirs.txt", "theirs\n"));
            let all = said(&out);
            assert_eq!(out.code, 1, "{all}");
            assert_eq!(out.code_word(), "ws/new-placing-blocked", "{all}");
            assert_eq!(names(&theirs), ["theirs.txt"]);
            let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
            assert_eq!(
                list.matches("worktree ").count(),
                if seam == STAGED { 1 } else { 2 },
                "{list}"
            );
            // Moved away, the printed command finishes it.
            let go_on = shell::advised(&all, "--continue")[0].to_string();
            let let_go = shell::advised(&all, "--abandon")[0].to_string();
            if resumed {
                std::fs::rename(&theirs, w.base.join("away")).unwrap();
                let out = shell::pasted(&w.base, &go_on);
                assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
                assert_eq!(text(&w.records()[0], &["state"]), "ready");
                assert_eq!(w.git(&theirs, &["status", "--porcelain"]), "");
            } else {
                let out = shell::pasted(&w.base, &let_go);
                assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
                assert_eq!(names(&theirs), ["theirs.txt"]);
                assert!(w.records().is_empty());
            }
        }
    }
}

/// The folder above the target is another one by the time the tree goes in it:
/// moved away with a new one in its place, or a link.
#[test]
fn a_folder_that_was_exchanged_gets_no_tree() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        for link in [false, true] {
            let s = Stopped::at("place-exchanged", seam, &[]);
            let parent = s.target.parent().unwrap().to_path_buf();
            let aside = s.w.base.join("aside.ws");
            std::fs::rename(&parent, &aside).unwrap();
            if link {
                ws_sandbox::link_dir(&aside, &parent);
            } else {
                std::fs::create_dir(&parent).unwrap();
            }
            let before = snapshot(&aside);
            let out = s.run("--continue");
            let all = said(&out);
            if !link && seam != "placing-recorded" {
                // Nothing of the run is there, and nothing was public: it is
                // built again, in the folder at the path.
                assert_eq!(out.code, 0, "{seam}: {all}");
                s.is_exact();
            } else {
                assert_eq!(out.code, 1, "{seam} {link}: {all}");
                assert!(!s.target.exists(), "{seam} {link}: {all}");
                let all = s.lets_go();
                assert!(!s.target.exists(), "{seam} {link}: {all}");
            }
            if link && seam != "placing-recorded" {
                // Its private folder was removed through the link, which leads
                // to it; nothing else was.
                assert!(names(&aside).is_empty(), "{seam}");
            } else if !link {
                assert_eq!(snapshot(&aside), before, "{seam}");
            }
            if link {
                ws_sandbox::unlink_dir(&parent);
            }
        }
    }
}

/// While the run is under way, too: the one held since the start decides.
#[test]
fn a_folder_that_is_exchanged_meanwhile_gets_no_tree() {
    let w = World::new("place-exchanged-now");
    let parent = w.base.join("mine");
    std::fs::create_dir(&parent).unwrap();
    let target = parent.join("wt");
    let args = ["ws", "new", "agent", "--path", target.to_str().unwrap()];
    let aside = w.base.join("aside");
    let mut exchanged = false;
    let out = paused(&w, PLACING, &args, || {
        if std::fs::rename(&parent, &aside).is_ok() {
            std::fs::create_dir(&parent).unwrap();
            exchanged = true;
        }
    });
    if !exchanged {
        eprintln!("SKIP: Windows keeps the folder from being moved meanwhile");
        assert_eq!(out.code, 0, "{}", said(&out));
        return;
    }
    assert_eq!(out.code_word(), "ws/new-parent-moved", "{}", said(&out));
    assert!(names(&parent).is_empty());
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
}

/// A folder that others may change by now takes no tree.
#[test]
fn a_folder_that_was_opened_to_others_gets_no_tree() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        let s = Stopped::at("place-opened", seam, &[]);
        let parent = s.target.parent().unwrap().to_path_buf();
        icacls(&parent, &["/grant", "*S-1-5-32-545:(DC)"]);
        s.refuses("ws/new-parent-unsafe");
        assert!(!s.target.exists());
        let all = s.lets_go();
        assert!(!s.target.exists(), "{seam}: {all}");
        if seam == "placing-recorded" {
            assert!(s.tree().join("README.md").exists(), "kept: {all}");
            assert!(all.contains(s.tree().to_str().unwrap()), "{all}");
        }
    }
}

/// Somebody registered a worktree at the target since.
#[test]
fn a_registration_at_the_target_is_not_shared() {
    let s = Stopped::at("place-registered", "staged-private", &[]);
    let target = s.target.to_str().unwrap();
    s.w.git(
        &s.w.proj(),
        &["worktree", "add", "-q", "--detach", target, "HEAD"],
    );
    std::fs::remove_dir_all(&s.target).unwrap();
    s.refuses("ws/new-target-registered");
    s.lets_go();
    let list = s.w.git(&s.w.proj(), &["worktree", "list", "--porcelain"]);
    assert_eq!(list.matches("worktree ").count(), 2, "theirs stays: {list}");
}

/// The folder given with --path is the user's: it is not made again.
#[test]
fn a_folder_of_the_users_is_not_made_again() {
    let w = World::new("place-gone");
    let parent = w.base.join("mine");
    std::fs::create_dir(&parent).unwrap();
    let target = parent.join("wt");
    let s = Stopped::in_world(w, "intent-recorded", &["--path", target.to_str().unwrap()]);
    std::fs::remove_dir(&parent).unwrap();
    s.refuses("ws/new-no-parent");
    assert!(!parent.exists());
    std::fs::create_dir(&parent).unwrap();
    s.goes_on();
    s.is_exact();
}

/// A program has the marker or the folder at the target open: that is no
/// answer, so neither verb takes the tree for somebody else's.
#[test]
fn a_target_that_cannot_be_read_is_no_answer() {
    let s = Stopped::at("place-unread", "placed-recorded", &[]);
    let held = support::Unreadable::new(&s.target.join(MARKER));
    s.refuses("ws/cannot-tell");
    let out = s.run("--abandon");
    assert_eq!(out.code_word(), "ws/cannot-tell", "{}", said(&out));
    assert_eq!(s.state().as_deref(), Some("creating"));
    drop(held);
    s.goes_on();
    s.is_exact();
}

/// Who may use a finished workspace is read, not assumed.
#[test]
fn the_access_that_is_told_is_the_folders() {
    for (opened, flag) in [(false, "--json"), (true, "--json")] {
        let s = Stopped::at("place-access", "placed-recorded", &[]);
        if opened {
            icacls(&s.target, &["/grant", "*S-1-5-32-545:(OI)(CI)(RX)"]);
        }
        let out = s.w.ckpt(&["ws", "new", "agent", "--continue", flag]);
        assert_eq!(out.code, 0, "{}", said(&out));
        let private = get(&out.json(), &["access", "private"]).clone();
        assert_eq!(private, JsonValue::Bool(!opened), "{}", said(&out));
    }
    let s = Stopped::at("place-access-text", "placed-recorded", &[]);
    icacls(&s.target, &["/grant", "*S-1-5-32-545:(OI)(CI)(RX)"]);
    let all = s.goes_on();
    assert!(all.contains("not private to you any more"), "{all}");
    let shown = shell::pasted(&s.w.base, shell::starting(&all, "icacls ")[0]);
    assert_eq!(shown.code, 0, "{}{}", shown.stdout, shown.stderr);
}

/// Every printed command, in a folder whose name PowerShell takes apart.
#[test]
fn the_printed_commands_hold_with_odd_paths() {
    let w = World::new("place-odd");
    let odd = "a $home `t it's \u{2019}q\u{2018} \u{201c}d\u{201d} & %TEMP% [x]";
    let parent = w.base.join(odd);
    std::fs::create_dir(&parent).unwrap();
    let target = parent.join("wt");
    let s = Stopped::in_world(w, "placing-recorded", &["--path", target.to_str().unwrap()]);
    // What `ws list` and a second `ws new` say ends it.
    for (args, flag) in [
        (&["ws", "list"][..], "--continue"),
        (&["ws", "new", "agent"][..], "--abandon"),
    ] {
        let all = said(&s.w.ckpt(args));
        let told = shell::advised(&all, flag);
        assert_eq!(told.len(), 1, "{all}");
        if flag == "--abandon" {
            let out = shell::pasted(&s.w.base, told[0]);
            assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
            // Let go of, it can be made a workspace again as told.
            let adopt = shell::starting(&out.stdout, "ckpt ws adopt ")[0].to_string();
            let out = shell::pasted(&s.w.base, &adopt);
            assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
            assert_eq!(s.state().as_deref(), Some("ready"));
        }
    }
}
