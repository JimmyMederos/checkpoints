//! The tree is private from its first moment, as `ws new` makes one, and the
//! container it is built in is trusted only while it is ckpt's alone.

use super::holder::{Hold, Holder};
use super::*;

/// Owner and access list, as Windows writes them.
fn access(path: &Path) -> String {
    let quoted = checkpoint_format::shell_quote(path.to_str().unwrap());
    let script = format!("(Get-Acl -LiteralPath {quoted}).Sddl");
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
    let grant = shell::starting(&said.stdout, "icacls ")[0];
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
        assert!(!container.join("tree/.git").exists(), "nothing is written");
        if with_git {
            let project = gone.sb().project();
            let trees = git(&project, &["worktree", "list", "--porcelain"]);
            assert_eq!(trees.matches("worktree ").count(), 1, "{trees}");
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

/// The same in a later run, before and after Git knows the workspace: only
/// `--abandon` goes on. Others can have put their files in it by then, so no
/// text tells a command that removes it; also when only the tree was opened.
#[test]
fn a_container_that_was_opened_after_the_registration() {
    for (seam, what) in [
        ("ws-restore:registering-recorded", ""),
        ("ws-restore:published", "tree"),
        ("ws-restore:placing-recorded", ""),
        ("ws-restore:placing-recorded", "tree"),
    ] {
        // A quote in every path that is printed.
        let gone = linked("private-it's-published");
        gone.killed(&[], seam);
        let container = containers(gone.parent()).remove(0);
        open_to_all(&container.join(what));
        write(&container, "tree/theirs.txt", "not ckpt's\n");
        let before = everything(&container);
        let (code, message) = refusal(&gone.restore(&["--yes"]));
        assert_eq!(code, "fs/private-dir-changed", "{seam}: {message}");
        same(&everything(&container), &before);
        let advised = |flag| shell::advised(&message, flag);
        assert_eq!(advised("--yes"), Vec::<&str>::new(), "{message}");
        assert_eq!(advised("--abandon").len(), 1, "{message}");
        assert!(!message.contains("Remove-Item"), "{message}");
        let done = shell::pasted(&gone.sb().0, advised("--abandon")[0]);
        assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
        let told = |out: &Out| {
            let said = format!("{seam}, {what:?}: {}{}", out.stdout, out.stderr);
            assert!(!said.contains("Remove-Item"), "{said}");
            assert!(said.contains(container.to_str().unwrap()), "{said}");
        };
        told(&done);
        assert!(done.stdout.contains("  kept "), "{}", done.stdout);
        same(&everything(&container), &before);
        assert!(!gone.w.tree.exists(), "{seam}");
        assert_eq!(gone.w.state(), "reclaimed");
        // The files can still come back, beside what was kept.
        if what.is_empty() && seam.ends_with("registering-recorded") {
            let again = gone.sb().ckpt(&["ws", "restore", "alpha", "--dry-run"]);
            told(&again);
        }
        let out = gone.restore(&["--files-only", "--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(!out.stdout.contains("Remove-Item"), "{}", out.stdout);
        assert_eq!(work_in(&gone.w.tree), gone.work);
        same(&everything(&container), &before);
    }
}

/// One that is ckpt's alone is named with the command that removes it, and the
/// command does.
#[test]
fn a_container_that_is_still_private_can_be_removed_as_told() {
    let gone = plain("private-it's-left");
    gone.killed(&[], "ws-restore:staged-recorded-unplaced");
    let container = containers(gone.parent()).remove(0);
    let plan = gone.sb().ckpt(&["ws", "restore", "alpha", "--dry-run"]);
    let out = gone.sb().ckpt(&["ws", "restore", "alpha", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let command = |out: &Out| {
        let all = shell::starting(&out.stdout, "Remove-Item -Recurse");
        all.first().map(|part| part.to_string())
    };
    assert_eq!(command(&plan), command(&out), "{}", plan.stdout);
    let done = shell::pasted(&gone.sb().0, &command(&out).expect("the command"));
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(!container.exists());
    gone.comes_back();
}

/// `$`, a backtick and the quotes that PowerShell takes for its own, in the path
/// of every command that is printed.
#[test]
fn the_printed_commands_hold_with_odd_paths() {
    let sb = Sandbox::new("private-odd");
    let odd = "a $home `t it's \u{2019}q\u{2018} \u{201c}d\u{201d} & %TEMP% [x]";
    let tree = sb.ws_dir().join(odd).join("alpha");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    let id = sb.adopt(&tree);
    let gone = reclaimed(World { sb, tree, id });
    let dir = &gone.sb().0;
    let ends_well = |command: &str| {
        let done = shell::pasted(dir, command);
        assert_eq!(done.code, 0, "{command}: {}{}", done.stdout, done.stderr);
        done
    };
    let starting = |out: &Out, head: &str| {
        let all = shell::starting(&out.stdout, head);
        let first = all.first();
        first
            .unwrap_or_else(|| panic!("{head}: {}", out.stdout))
            .to_string()
    };
    // The folder is empty, and is removed as told.
    std::fs::create_dir(&gone.w.tree).unwrap();
    let out = gone.sb().ckpt(&["ws", "restore", "alpha", "--dry-run"]);
    ends_well(&starting(&out, "[IO.Directory]::Delete("));
    assert!(!gone.w.tree.exists());
    // Let go of, with what it left, and then finished.
    gone.killed(&[], "ws-restore:staged-recorded-unplaced");
    let listed = gone.sb().ckpt(&["ws", "list"]).stdout;
    let out = ends_well(shell::advised(&listed, "--abandon")[0]);
    ends_well(&starting(&out, "Remove-Item -Recurse"));
    assert_eq!(containers(gone.parent()), Vec::<PathBuf>::new());
    gone.killed(&[], "ws-restore:staged-recorded-unplaced");
    let out = ends_well(shell::advised(&listed, "--yes")[0]);
    assert_eq!(work_in(&gone.w.tree), gone.work);
    let grant = starting(&out, "icacls ").replace("ACCOUNT", "*S-1-5-19");
    ends_well(&grant);
    assert!(access(&gone.w.tree.join("src/lib.rs")).contains("LS"));
}

/// The tree is placed and proven, and its empty container was opened: that is
/// left and told, and the workspace is ready.
#[test]
fn an_opened_container_does_not_keep_a_placed_tree_from_being_ready() {
    for with_git in [false, true] {
        let (gone, seam) = match with_git {
            true => (linked("private-done-git"), "ws-restore:renamed-unrecorded"),
            false => (plain("private-done"), "ws-restore:placed-record-unfinished"),
        };
        gone.killed(&[], seam);
        let container = containers(gone.parent()).remove(0);
        open_to_all(&container);
        let before = everything(&container);
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(gone.w.state(), "ready");
        assert_eq!(work_in(&gone.w.tree), gone.work);
        same(&everything(&container), &before);
        let doc = json(&out);
        let said = notes(&doc);
        assert!(said.contains("not as private"), "{said}");
        assert!(!said.contains("Remove-Item"), "{said}");
        let left = get(&doc, &["leftovers"]).as_array().unwrap();
        assert!(left.is_empty(), "{left:?}");
    }
}

/// A folder of somebody else that stands where a tree was staged is not
/// written in: the `.git` goes through the handle of the tree that was proven
/// to be private.
#[test]
fn no_git_file_is_written_in_a_tree_that_was_opened() {
    for seam in [STAGED, "ws-restore:prepared-before-publication"] {
        let gone = linked("private-git-file");
        let mut container = None;
        let out = gone.paused(&[], seam, || {
            let found = containers(gone.parent()).remove(0);
            open_to_all(&found.join("tree"));
            container = Some(found);
        });
        let container = container.unwrap();
        let (code, message) = refusal(&out);
        assert_eq!(code, "fs/private-dir-changed", "{seam}: {message}");
        assert!(!message.contains("Remove-Item"), "{message}");
        assert!(!container.join("tree/.git").exists(), "{seam}");
        assert_eq!(gone.w.state(), "reclaimed", "{seam}");
        let project = gone.sb().project();
        let trees = git(&project, &["worktree", "list", "--porcelain"]);
        assert_eq!(trees.matches("worktree ").count(), 1, "{trees}");
        let staging = project.join(".git/ckpt-staging");
        let left = std::fs::read_dir(staging).into_iter().flatten().count();
        assert_eq!(left, 0, "the private registration is gone");
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(work_in(&gone.w.tree), gone.work);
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
