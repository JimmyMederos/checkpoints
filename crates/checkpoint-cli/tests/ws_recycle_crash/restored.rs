//! `ws restore` of a workspace whose tree was recycled: only beside the new
//! one, and a restore that stops there goes on or is let go of.

use super::*;

fn recycled(tag: &str) -> (World, String, String) {
    let (w, _, c2) = setup(tag);
    let old = old_id(&w);
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    (w, old, c2)
}

#[test]
fn it_does_not_come_back_over_the_new_workspace() {
    if !sudo_ok("it_does_not_come_back_over_the_new_workspace") {
        return;
    }
    let (w, old, c2) = recycled("recycled-restore-over");
    let tree = w.ws("agent-2");
    let before = snapshot(&tree);
    for flag in ["--yes", "--dry-run"] {
        let out = ck(&w, &["ws", "restore", &old, flag]);
        assert_ne!(out.code, 0, "{flag}: {}", out.stdout);
        let said = format!("{}{}", out.stdout, out.stderr);
        assert!(said.contains("--to"), "{flag}: {said}");
        assert!(snapshot(&tree) == before, "{flag}");
    }
    assert_eq!(state_of(&w, "agent-1"), "recycled");
    assert_exact(&w, &tree, &c2, "over");
    assert_rescued(&w, "over");
}

#[test]
fn a_restore_of_it_that_stopped_goes_on_or_is_let_go_of() {
    if !sudo_ok("a_restore_of_it_that_stopped_goes_on_or_is_let_go_of") {
        return;
    }
    for seam in [
        "ws-restore:intent-recorded-nothing-staged",
        "ws-restore:staged-recorded-unplaced",
        "ws-restore:published",
    ] {
        for end in ["--yes", "--abandon"] {
            let at = format!("{seam} {end}");
            let (w, old, c2) = recycled("recycled-restore-stopped");
            let new = snapshot(&w.ws("agent-2"));
            let to = w.base.join("beside");
            let to = to.to_str().unwrap();
            let out = w.ckpt_crash(seam, &["ws", "restore", &old, "--to", to, "--yes"]);
            assert!(out.stdout.contains("CRASH-POINT"), "{at}: {}", out.stderr);
            assert_eq!(state_of(&w, "agent-1"), "restoring", "{at}");
            let args = match end {
                "--yes" => vec!["ws", "restore", &old, "--to", to, "--yes"],
                _ => vec!["ws", "restore", &old, "--abandon"],
            };
            let out = ck(&w, &args);
            assert_eq!(out.code, 0, "{at}: {}{}", out.stdout, out.stderr);
            if end == "--yes" {
                assert_eq!(state_of(&w, "agent-1"), "ready", "{at}");
                let notes = fs::read_to_string(Path::new(to).join("notes/HANDOFF.md"));
                assert_eq!(notes.unwrap(), "handoff\n", "{at}");
            } else {
                // A recycled one again, not a reclaimed one.
                assert_eq!(state_of(&w, "agent-1"), "recycled", "{at}");
                assert!(!Path::new(to).exists(), "{at}");
                assert_rescued(&w, &at);
            }
            assert!(snapshot(&w.ws("agent-2")) == new, "{at}");
            assert_exact(&w, &w.ws("agent-2"), &c2, &at);
        }
    }
}
