//! What somebody put or changed in the hidden folders of a `ws new` that stopped,
//! on Linux: the cases of `ws_new_windows/work.rs` and `killed.rs`, as they are
//! there, and a folder that others can write in (docs/HAZARDS.md H165).
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/advised.rs"]
mod advised;
#[path = "ws_new_windows/killed.rs"]
mod killed;
#[path = "cli/ws_new_stopped.rs"]
mod stopped;
#[path = "cli/ws_new_support.rs"]
mod support;
#[path = "ws_new_windows/work.rs"]
mod work;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use stopped::{said, Stopped, MARKER};
use support::{names, snapshot, write, World};

/// Others can write in the folder by then, so what is in it need not be what
/// ckpt put there: nothing of it is placed, and it is left whole.
#[test]
fn nothing_is_placed_from_a_folder_that_others_can_write_in() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        let s = Stopped::at("work-shared", seam, &[]);
        let mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&s.container, mode).unwrap();
        };
        mode(0o777);
        let before = snapshot(&s.container);
        let all = s.refuses("fs/private-dir-changed");
        assert!(all.contains(s.container.to_str().unwrap()), "{seam}: {all}");
        assert_eq!(snapshot(&s.container), before, "{seam}: {all}");
        assert!(!s.target.exists(), "{seam}: {all}");
        if seam == "published" {
            // Closed again, it is as it was.
            mode(0o700);
            s.goes_on();
            s.is_exact();
            continue;
        }
        let all = s.lets_go();
        assert!(all.contains(s.container.to_str().unwrap()), "{seam}: {all}");
        assert!(!all.contains("rm -rf"), "{seam}: {all}");
        assert!(s.tree().join("README.md").exists(), "{seam}: {all}");
        assert!(!s.target.exists(), "{seam}: {all}");
    }
}

/// The same, opened to others while the run goes on: it is asked again right
/// before the tree is renamed.
#[test]
fn a_folder_that_is_opened_to_others_meanwhile_is_not_placed_from() {
    let s = Stopped::at("work-shared-late", "published", &[]);
    let (signal, release) = (s.w.base.join("signal"), s.w.base.join("release"));
    let mut child =
        s.w.ckpt_command(&["ws", "new", "agent", "--continue"])
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", "ws-new:placing-before-rename")
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        if child.try_wait().unwrap().is_some() || Instant::now() > until {
            let _ = child.kill();
            panic!("the pause never came");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let opened = std::fs::Permissions::from_mode(0o777);
    std::fs::set_permissions(&s.container, opened).unwrap();
    std::fs::write(&release, "go\n").unwrap();
    // (The pause gives up by itself when nobody releases it.)
    let out = child.wait_with_output().unwrap();
    let all = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{all}");
    assert!(all.contains("fs/private-dir-changed"), "{all}");
    assert!(!s.target.exists(), "{all}");
    assert!(s.tree().join("README.md").exists(), "{all}");
}

/// The branch stays, and what is printed removes it: not while a worktree has it,
/// and not with a commit that is nowhere else.
#[test]
fn the_command_for_the_kept_branch_holds() {
    let s = Stopped::at("work-branch", "published", &[]);
    let all = s.lets_go();
    assert!(s.has_branch(), "{all}");
    let told = advised::starting(&all, "git -C ");
    assert_eq!(told.len(), 1, "{all}");
    let pasted = || {
        let out = std::process::Command::new("sh")
            .args(["-c", told[0]])
            .output();
        out.unwrap().status.success()
    };
    let mine = ["commit-tree", "-m", "mine", "HEAD^{tree}", "-p", "HEAD"];
    let mine = s.w.git(&s.w.proj(), &mine);
    let set = |to: &str| {
        s.w.git(&s.w.proj(), &["update-ref", "refs/heads/agent", to])
    };
    set(mine.trim());
    assert!(!pasted() && s.has_branch());
    set(&s.commit);
    assert!(pasted() && !s.has_branch());
}
