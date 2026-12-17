//! A build tool takes a source that is not later than its output for unchanged
//! (H154): whenever somebody built in the tree of a recycle that stopped, every
//! file that the recycle wrote is later than that.

use std::time::{Duration, SystemTime};

use super::*;

fn written(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

#[test]
fn all_that_was_placed_is_later_than_a_build_in_a_stopped_recycle() {
    if !sudo_ok("all_that_was_placed_is_later_than_a_build_in_a_stopped_recycle") {
        return;
    }
    for seam in [
        "ws-recycle:clearing-recorded",
        "ws-recycle:cleared-unplaced",
        "ws-recycle:mid-place",
        "ws-recycle:placed-git-unswitched",
        "ws-recycle:head-moved-index-unwritten",
    ] {
        let (w, _, c2) = setup("times-resumed");
        let tree = w.ws("agent-1");
        // One file that stays, and one that is written anew for its other name.
        let kept = identity(&tree.join("keep/k05.txt"));
        let outside = w.base.join("outside");
        fs::hard_link(tree.join("keep/k06.txt"), &outside).unwrap();
        let linked = identity(&outside);
        kill(&w, seam, &c2);
        std::thread::sleep(Duration::from_millis(50));
        let built = tree.join("target/debug/built-meanwhile");
        fs::write(&built, "from half a tree\n").unwrap();
        let at = written(&built);
        let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        for placed in [
            "src/main.rs",
            "src/deep",
            "gen/g00.txt",
            "gen/g29.txt",
            "keep/k03.txt",
            "keep/k06.txt",
        ] {
            assert!(written(&tree.join(placed)) > at, "{seam}: {placed}");
        }
        assert_eq!(identity(&tree.join("keep/k05.txt")), kept, "{seam}");
        assert_eq!(identity(&outside), linked, "{seam}");
        assert_exact(&w, &tree, &c2, seam);
    }
}

/// A file that stays keeps its time, whatever time that is: one in the same
/// millisecond as the start, or after it (W62).
#[test]
fn a_file_that_stays_keeps_its_time_whatever_it_says() {
    if !sudo_ok("a_file_that_stays_keeps_its_time_whatever_it_says") {
        return;
    }
    let (w, _, c2) = setup("times-kept-late");
    let tree = w.ws("agent-1");
    kill(&w, "ws-recycle:placed-git-unswitched", &c2);
    let kept = tree.join("keep/k05.txt");
    let file = fs::File::options().write(true).open(&kept).unwrap();
    file.set_modified(SystemTime::now()).unwrap();
    drop(file);
    let at = written(&kept);
    std::thread::sleep(Duration::from_millis(50));
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(written(&kept), at);
    assert_exact(&w, &tree, &c2, "kept");
}

/// A file that a run which stopped wrote anew for its other name is written
/// anew by the run that goes on, also when that name went meanwhile: what the
/// record says was written is what was (W62). So a file that kept its id kept
/// its time.
#[test]
fn a_file_written_anew_stays_so_when_its_other_name_went() {
    if !sudo_ok("a_file_written_anew_stays_so_when_its_other_name_went") {
        return;
    }
    let (w, _, c2) = setup("times-anew-unlinked");
    let tree = w.ws("agent-1");
    let outside = w.base.join("outside");
    fs::hard_link(tree.join("keep/k06.txt"), &outside).unwrap();
    kill(&w, "ws-recycle:clearing-recorded", &c2);
    fs::remove_file(&outside).unwrap();
    let before = identity(&tree.join("keep/k06.txt"));
    let seam = "ws-recycle:cleared-unplaced";
    let out = w.ckpt_crash(seam, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert!(out.stdout.contains(seam), "{}{}", out.stdout, out.stderr);
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_ne!(identity(&tree.join("keep/k06.txt")).0, before.0);
    assert_exact(&w, &tree, &c2, "anew");
}
