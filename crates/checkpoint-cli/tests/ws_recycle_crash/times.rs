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
