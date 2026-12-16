//! The tree is private from its first moment, as `ws new` makes one, and the
//! container it is built in is trusted only while it is ckpt's alone.

use super::holder::{Hold, Holder};
use super::*;

/// Owner and access list, as Windows writes them.
fn access(path: &Path) -> String {
    let script = format!("(Get-Acl -LiteralPath '{}').Sddl", path.display());
    run(
        "powershell",
        &[&"-NoProfile", &"-NonInteractive", &"-Command", &script],
    )
    .trim()
    .to_string()
}

#[test]
fn the_tree_is_as_private_as_a_new_one() {
    let w = World::new("private-like-new");
    let file = w.at("src/main.rs");
    let new = (access(&w.tree), access(&file));
    assert!(new.0.contains("D:P"), "{}", new.0);
    let gone = reclaimed(w);
    let mut held = Vec::new();
    let out = gone.paused(&[], STAGED, || {
        for container in containers(gone.parent()) {
            let tree = container.join("tree");
            held.push((access(&container), access(&tree.join("src/main.rs"))));
        }
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        held,
        std::slice::from_ref(&new),
        "the container, while it is built"
    );
    assert_eq!((access(&gone.w.tree), access(&file)), new);
    // One that was adopted, in a folder that others may read, too.
    let gone = plain("private-adopted");
    run(
        "icacls",
        &[&gone.parent(), &"/grant", &"*S-1-5-32-545:(OI)(CI)(RX)"],
    );
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let mine = |sddl: &str| sddl.split_once("D:").unwrap().1.to_string();
    assert_eq!(mine(&access(&gone.w.tree)), mine(&new.0));
    // It is told, with the command that opens it.
    let said = gone.sb().ckpt(&["ws", "reclaim", &gone.w.id, "--yes"]);
    assert_eq!(said.code, 0, "{}{}", said.stdout, said.stderr);
    let said = gone.sb().ckpt(&["ws", "restore", &gone.w.id, "--yes"]);
    assert_eq!(said.code, 0, "{}{}", said.stdout, said.stderr);
    let grant = said
        .stdout
        .split('`')
        .find(|part| part.starts_with("icacls "))
        .expect("the command");
    let done = shell::pasted(&gone.sb().0, &grant.replace("ACCOUNT", "*S-1-5-19"));
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(access(&gone.w.tree.join("src/lib.rs")).contains("LS"));
}

/// Somebody else could have put anything in it.
#[test]
fn a_container_that_was_opened_is_not_placed() {
    for with_git in [false, true] {
        let gone = match with_git {
            true => linked("private-opened-git"),
            false => plain("private-opened"),
        };
        let mut container = None;
        let out = gone.paused(&[], STAGED, || {
            let found = containers(gone.parent());
            assert_eq!(found.len(), 1, "{found:?}");
            open_to_all(&found[0]);
            write(&found[0], "tree/theirs.txt", "not ckpt's\n");
            container = found.into_iter().next();
        });
        let container = container.unwrap();
        let (code, message) = refusal(&out);
        assert_eq!(code, "fs/private-dir-changed", "{message}");
        assert!(message.contains(container.to_str().unwrap()), "{message}");
        assert!(!gone.w.tree.exists());
        assert!(container.join("tree/theirs.txt").exists(), "not removed");
        if with_git {
            assert_eq!(gone.w.state(), "restoring");
            let project = gone.sb().project();
            let trees = git(&project, &["worktree", "list", "--porcelain"]);
            assert_eq!(trees.matches("worktree ").count(), 1, "{trees}");
            let abandon = shell::advised(&message, "--abandon");
            assert_eq!(abandon.len(), 1, "{message}");
            let done = shell::pasted(&gone.sb().0, abandon[0]);
            assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
        }
        assert_eq!(gone.w.state(), "reclaimed");
        assert!(container.join("tree/theirs.txt").exists(), "not removed");
        // The next one does not need it, and leaves it alone.
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(work_in(&gone.w.tree), gone.work);
        assert!(container.join("tree/theirs.txt").exists(), "not removed");
    }
}

/// The same after Git knows the workspace: only `--abandon` goes on.
#[test]
fn a_container_that_was_opened_after_the_registration() {
    for seam in ["ws-restore:published", "ws-restore:placing-recorded"] {
        let gone = linked("private-published");
        gone.killed(&[], seam);
        let container = containers(gone.parent()).remove(0);
        open_to_all(&container);
        let (code, message) = refusal(&gone.restore(&["--yes"]));
        assert_eq!(code, "fs/private-dir-changed", "{message}");
        let advised = |flag| shell::advised(&message, flag);
        assert_eq!(advised("--yes"), Vec::<&str>::new(), "{message}");
        assert_eq!(advised("--abandon").len(), 1, "{message}");
        let done = shell::pasted(&gone.sb().0, advised("--abandon")[0]);
        assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
        // Before it was about to be placed nothing in it was anybody's but
        // ckpt's; after that it can be the owner's, and no command removes it.
        let public = seam == "ws-restore:placing-recorded";
        let removes = |out: &Out| out.stdout.contains("Remove-Item");
        assert_eq!(removes(&done), !public, "{seam}: {}", done.stdout);
        assert_eq!(done.stdout.contains("  kept "), public, "{}", done.stdout);
        assert_eq!(work_in(&container.join("tree")), gone.work, "{seam}");
        assert!(!gone.w.tree.exists(), "{seam}");
        assert_eq!(gone.w.state(), "reclaimed");
        // The files can still come back, beside what was kept.
        let out = gone.restore(&["--files-only", "--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(removes(&out), !public, "{seam}: {}", out.stdout);
        assert_eq!(work_in(&gone.w.tree), gone.work);
        assert_eq!(work_in(&container.join("tree")), gone.work, "{seam}");
    }
}

/// A program of another token of this user cannot look into it either way; one
/// with this token is not kept out, and does not stop the restore.
#[test]
fn a_program_that_waits_in_the_folder_above() {
    let gone = plain("private-watched");
    let watcher = Holder::new(Hold::Watch, gone.parent());
    gone.comes_back();
    watcher.release();
}
