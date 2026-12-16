//! `--abandon` that is killed at any of its own steps, and one that meets a
//! program in its way.

use super::*;

/// Killed at each of its seams, then run again (or `--continue`d): it ends as
/// the one that was not killed.
#[test]
fn an_abandon_that_is_killed_is_finished_by_the_next() {
    let mut executed = std::collections::BTreeSet::new();
    for (stopped_at, seams) in [
        (
            "published",
            &[
                "abandon-unregistered",
                "abandon-cleared",
                "abandon-unrecorded",
            ][..],
        ),
        (
            "placing-recorded",
            &[
                "abandon-placed",
                "abandon-unregistered",
                "abandon-cleared",
                "abandon-unrecorded",
            ][..],
        ),
    ] {
        for seam in seams {
            for next in ["--abandon", "--continue"] {
                let s = Stopped::at("go-killed", stopped_at, &[]);
                let full = format!("ws-new:{seam}");
                let out = s.w.ckpt_crash(&full, &["ws", "new", "agent", "--abandon"]);
                assert!(out.stdout.contains(&full), "{}", said(&out));
                executed.insert(full);
                assert_eq!(s.state().as_deref(), Some("creating"), "{seam}");
                let at = format!("{stopped_at}, {seam}, {next}");
                let out = s.run(next);
                if out.code == 0 && next == "--continue" {
                    // Nothing was public, so it is made once more; or it was
                    // placed and is still whole.
                    s.is_exact();
                    s.nothing_left();
                    continue;
                }
                let all = if next == "--continue" {
                    assert_eq!(out.code_word(), "ws/new-not-ours", "{at}: {}", said(&out));
                    s.lets_go()
                } else {
                    assert_eq!(out.code, 0, "{at}: {}", said(&out));
                    said(&out)
                };
                assert_eq!(s.state(), None, "{at}: {all}");
                s.no_lock(&at);
                assert!(!s.container.exists() && !s.private.exists(), "{at}: {all}");
                let public = stopped_at != "published";
                assert_eq!(s.target.exists(), public, "{at}: {all}");
                assert!(s.has_branch(), "{at}: {all}");
                if public {
                    assert_eq!(
                        snapshot(&s.target),
                        s.w.git_checkout_snapshot(&s.commit),
                        "{at}"
                    );
                }
            }
        }
    }
    let declared: std::collections::BTreeSet<String> =
        checkpoint_store::seam::WS_NEW_ABANDON_CRASH_POINTS
            .iter()
            .map(|name| name.to_string())
            .collect();
    assert_eq!(executed, declared);
}

/// A program has a file of the hidden tree open, and lets nobody move or delete
/// it: the run says so, keeps its record, and ends once it is closed.
#[test]
fn a_program_in_the_way_only_delays_it() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        for flag in ["--continue", "--abandon"] {
            let s = Stopped::at("go-held", seam, &[]);
            let held = held_open(&s.tree().join("README.md"));
            let out = s.run(flag);
            let all = said(&out);
            if out.code != 0 {
                assert_eq!(s.state().as_deref(), Some("creating"), "{seam}: {all}");
                assert_eq!(shell::advised(&all, "--abandon").len(), 1, "{all}");
            }
            assert_ne!(out.code, 0, "{seam} {flag}: {all}");
            drop(held);
            let out = s.run(flag);
            assert_eq!(out.code, 0, "{seam} {flag}: {}", said(&out));
            if flag == "--continue" {
                s.is_exact();
            }
            s.nothing_left();
        }
    }
}

/// The branch that the run made stays, as on Linux, with the command that
/// removes it: Git refuses that one when the branch has commits of its own, or
/// is checked out.
#[test]
fn the_branch_is_kept_and_named() {
    for (seam, made) in [
        ("staged-private", false),
        ("branching-recorded", false),
        ("branch-made", true),
        ("published", true),
    ] {
        let s = Stopped::at("go-branch", seam, &[]);
        assert_eq!(s.has_branch(), made, "{seam}");
        let all = s.lets_go();
        s.nothing_left();
        assert!(!s.target.exists());
        assert_eq!(s.has_branch(), made, "{seam}: {all}");
        let told = shell::starting(&all, "git -C ");
        assert_eq!(told.len(), usize::from(made), "{seam}: {all}");
        if !made {
            continue;
        }
        assert!(all.contains("branch agent, at "), "{seam}: {all}");
        // Its name is not taken for good: the refusal says what to do with it.
        let again = s.w.ckpt(&["ws", "new", "agent"]);
        let said_again = said(&again);
        assert_eq!(again.code_word(), "ws/new-branch-exists", "{said_again}");
        for way in [
            "--detach --rev 'agent'",
            "git switch 'agent'",
            "branch -d 'agent'",
        ] {
            assert!(said_again.contains(way), "{way}: {said_again}");
        }
        let detached =
            s.w.ckpt(&["ws", "new", "agent", "--detach", "--rev", "agent"]);
        assert_eq!(detached.code, 0, "{}", said(&detached));
        s.w.git(&s.w.ws("agent"), &["switch", "-q", "agent"]);
        // Checked out, then with a commit of its own: Git keeps it.
        assert_ne!(shell::pasted(&s.w.base, told[0]).code, 0);
        s.w.git(&s.w.ws("agent"), &["switch", "-q", "--detach"]);
        let mine = s.w.git(
            &s.w.proj(),
            &["commit-tree", "-m", "mine", "HEAD^{tree}", "-p", "HEAD"],
        );
        s.w.git(
            &s.w.proj(),
            &["update-ref", "refs/heads/agent", mine.trim()],
        );
        assert_ne!(shell::pasted(&s.w.base, told[0]).code, 0);
        assert!(s.has_branch());
        s.w.git(&s.w.proj(), &["update-ref", "refs/heads/agent", "HEAD"]);
        let gone = shell::pasted(&s.w.base, told[0]);
        assert_eq!(gone.code, 0, "{}{}", gone.stdout, gone.stderr);
        assert!(!s.has_branch());
    }
    // One of that name that somebody else made, at the very commit.
    let s = Stopped::at("go-branch-theirs", "branching-recorded", &[]);
    s.w.git(&s.w.proj(), &["branch", "agent"]);
    let all = s.lets_go();
    assert!(s.has_branch(), "{all}");
}

/// A detached one has none.
#[test]
fn a_detached_run_ends_as_well() {
    for flag in ["--continue", "--abandon"] {
        let s = Stopped::at("go-detached", "published", &["--detach"]);
        if flag == "--continue" {
            s.goes_on();
            assert_eq!(s.w.git(&s.target, &["status", "--porcelain"]), "");
        } else {
            s.lets_go();
            s.nothing_left();
        }
        assert!(!s.has_branch());
    }
}

/// A tree that may have been public and has no place to go is left in its
/// folder, with the mark that says so, whoever took that away meanwhile.
#[test]
fn a_tree_that_stays_hidden_keeps_its_mark() {
    let s = Stopped::at("go-mark", "placing-recorded", &[]);
    std::fs::remove_file(s.container.join("placing")).unwrap();
    write(&s.target, "theirs.txt", "theirs\n");
    let all = s.lets_go();
    assert!(all.contains(s.tree().to_str().unwrap()), "{all}");
    assert_eq!(names(&s.target), ["theirs.txt"]);
    assert_eq!(names(&s.container), ["placing", "tree"], "{all}");
    // So nothing offers to remove it later.
    let out = s.w.ckpt(&["ws", "new", "other"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(!said(&out).contains("Remove-Item"), "{}", said(&out));
    assert!(s.tree().join("README.md").exists());
}
