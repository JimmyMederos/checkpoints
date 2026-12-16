//! What a stopped run left cannot be looked at any more, or has something else
//! in its place. `--continue` does not go on with it, and `--abandon` always
//! ends the run: it leaves that as it is, names it, and frees the name.

use super::*;

/// A folder that cannot be read until this is dropped: a program holds it and
/// lets nobody else in. (An access list would not do: an account with the right
/// to back up every file reads past it.)
struct Denied(std::fs::File);

impl Denied {
    fn new(folder: &Path) -> Denied {
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let open = |shared: u32| {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(shared)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(folder)
        };
        // Somebody who looks at it just now is waited for.
        let held = (0..100).find_map(|_| {
            let held = open(0);
            if held.is_err() {
                std::thread::sleep(Duration::from_millis(50));
            }
            held.ok()
        });
        let denied = Denied(held.expect("a handle that nobody shares"));
        // (`read_dir` says of a folder that is held so that it is empty.)
        assert!(open(7).is_err(), "{folder:?}");
        denied
    }
}

const SEAMS: [&str; 4] = [
    "intent-recorded",
    "staged-private",
    "published",
    "placing-recorded",
];

/// `--continue` refuses and changes nothing; `--abandon` ends the run. What it
/// says.
fn only_lets_go(s: &Stopped, at: &str) -> String {
    let record = s.w.records();
    let out = s.run("--continue");
    let all = said(&out);
    assert_ne!(out.code, 0, "{at}: {all}");
    assert_eq!(s.w.records(), record, "{at}: {all}");
    assert_eq!(shell::advised(&all, "--abandon").len(), 1, "{at}: {all}");
    let all = s.lets_go();
    assert!(!all.contains("Remove-Item"), "{at}: {all}");
    assert!(!all.contains("::Delete("), "{at}: {all}");
    all
}

/// The name can be used again.
fn name_is_free(s: &Stopped, at: &str) {
    let path = s.w.base.join("again");
    let args = ["ws", "new", "agent", "--detach", "--path"];
    let out = s.w.ckpt(&[&args[..], &[path.to_str().unwrap()]].concat());
    assert_eq!(out.code, 0, "{at}: {}", said(&out));
}

/// The folder the tree is built in.
#[test]
fn a_container_that_cannot_be_read_is_let_go_of() {
    for seam in &SEAMS[1..] {
        let s = Stopped::at("unread-container", seam, &[]);
        let before = snapshot(&s.container);
        let denied = Denied::new(&s.container);
        let all = only_lets_go(&s, seam);
        assert!(all.contains(s.container.to_str().unwrap()), "{seam}: {all}");
        name_is_free(&s, seam);
        drop(denied);
        assert_eq!(snapshot(&s.container), before, "{seam}: {all}");
        assert!(!s.target.exists(), "{seam}: {all}");
    }
}

/// The folder above it cannot be read: that is not "nothing is there".
#[test]
fn a_folder_above_that_cannot_be_read_is_let_go_of() {
    for seam in &SEAMS[1..] {
        let s = Stopped::at("unread-folder", seam, &[]);
        let denied = Denied::new(s.container.parent().unwrap());
        let all = only_lets_go(&s, seam);
        assert!(all.contains(s.container.to_str().unwrap()), "{seam}: {all}");
        drop(denied);
        assert!(s.tree().join("README.md").exists(), "{seam}: {all}");
    }
}

/// The folder above it is a file by now.
#[test]
fn a_file_in_the_place_of_the_folder_above_is_let_go_of() {
    for seam in &SEAMS[1..] {
        let s = Stopped::at("unread-above", seam, &[]);
        let above = s.container.parent().unwrap().to_path_buf();
        let aside = s.w.base.join("aside.ws");
        std::fs::rename(&above, &aside).unwrap();
        std::fs::write(&above, "mine\n").unwrap();
        let before = snapshot(&aside);
        let all = only_lets_go(&s, seam);
        name_is_free(&s, seam);
        assert_eq!(std::fs::read(&above).unwrap(), b"mine\n", "{seam}: {all}");
        assert_eq!(snapshot(&aside), before, "{seam}: {all}");
    }
}

/// The folder of the private registrations, or this run's in it: a file in its
/// place, or one that cannot be read.
#[test]
fn a_private_registration_that_is_none_is_let_go_of() {
    for seam in &SEAMS[1..3] {
        for above in [true, false] {
            for denied in [true, false] {
                let at = format!("{seam}, above {above}, denied {denied}");
                let s = Stopped::at("unread-private", seam, &[]);
                let there = match above {
                    true => s.private.parent().unwrap().to_path_buf(),
                    false => s.private.clone(),
                };
                if !there.exists() {
                    // Published, so it is not there any more.
                    std::fs::create_dir(&there).unwrap();
                }
                let mut kept = None;
                if denied {
                    kept = Some(Denied::new(&there));
                } else {
                    std::fs::remove_dir_all(&there).unwrap();
                    std::fs::write(&there, "mine\n").unwrap();
                }
                let all = only_lets_go(&s, &at);
                assert!(all.contains(there.to_str().unwrap()), "{at}: {all}");
                assert!(!s.container.exists(), "{at}: {all}");
                if !denied {
                    assert_eq!(std::fs::read(&there).unwrap(), b"mine\n", "{at}");
                }
                drop(kept);
                assert!(there.exists(), "{at}: {all}");
            }
        }
    }
}

/// A folder of somebody's at the target, before the run could have placed
/// anything there.
#[test]
fn a_target_that_cannot_be_read_is_let_go_of() {
    for seam in SEAMS {
        let s = Stopped::at("unread-target", seam, &[]);
        write(&s.target, "theirs.txt", "theirs\n");
        let denied = Denied::new(&s.target);
        let all = only_lets_go(&s, seam);
        assert!(all.contains(s.target.to_str().unwrap()), "{seam}: {all}");
        name_is_free(&s, seam);
        drop(denied);
        assert_eq!(names(&s.target), ["theirs.txt"], "{seam}: {all}");
        let public = seam == "placing-recorded";
        assert_eq!(s.container.exists(), public, "{seam}: {all}");
    }
}

/// The registrations of the repository: the run's own cannot be looked for, and
/// no lock outlives the record that names it. Both verbs wait for it, and say so.
#[test]
fn registrations_that_cannot_be_listed_are_not_none() {
    let s = Stopped::at("unread-worktrees", "published", &[]);
    let denied = Denied::new(&s.w.proj().join(".git").join("worktrees"));
    for flag in ["--continue", "--abandon"] {
        let out = s.run(flag);
        let all = said(&out);
        assert_eq!(out.code_word(), "ws/new-git-unanswered", "{flag}: {all}");
        assert!(all.contains("worktrees"), "{flag}: {all}");
        assert_eq!(s.state().as_deref(), Some("creating"), "{flag}: {all}");
    }
    drop(denied);
    s.lets_go();
    s.nothing_left();
    // A file in its place is named too.
    let s = Stopped::at("unread-worktrees-file", "staged-private", &[]);
    let there = s.w.proj().join(".git").join("worktrees");
    let _ = std::fs::remove_dir_all(&there);
    std::fs::write(&there, "mine\n").unwrap();
    for flag in ["--continue", "--abandon"] {
        let out = s.run(flag);
        let all = said(&out);
        assert_eq!(out.code_word(), "ws/new-git-unanswered", "{flag}: {all}");
        assert!(all.contains(there.to_str().unwrap()), "{flag}: {all}");
    }
    assert_eq!(std::fs::read(&there).unwrap(), b"mine\n");
    std::fs::remove_file(&there).unwrap();
    s.lets_go();
    s.nothing_left();
}
