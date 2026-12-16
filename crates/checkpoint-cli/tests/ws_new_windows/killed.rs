//! `--abandon` that is killed at any of its own steps, on Windows and on Linux.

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

/// What it decided to keep is kept by the next one too: a file that somebody cut
/// short looks like one that a kill did, once nothing says that the tree was
/// whole.
#[test]
fn what_a_killed_abandon_kept_is_kept_by_the_next() {
    for seam in [
        "abandon-unregistered",
        "abandon-cleared",
        "abandon-unrecorded",
    ] {
        let s = Stopped::at("go-killed-kept", "published", &[]);
        std::fs::write(s.tree().join("README.md"), "the pro").unwrap();
        let full = format!("ws-new:{seam}");
        let out = s.w.ckpt_crash(&full, &["ws", "new", "agent", "--abandon"]);
        assert!(out.stdout.contains(&full), "{}", said(&out));
        let all = s.lets_go();
        assert!(all.contains("README.md"), "{seam}: {all}");
        let left = std::fs::read(s.tree().join("README.md"));
        assert_eq!(left.unwrap(), b"the pro", "{seam}: {all}");
        assert!(s.tree().join("two.txt").exists(), "{seam}: {all}");
        // And its marker is not left in it.
        assert!(!s.tree().join(MARKER).exists(), "{seam}: {all}");
    }
}
