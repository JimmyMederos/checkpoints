//! A project that was moved keeps its workspaces, and the one that was copied
//! from it does not get them.

use super::*;

impl Project {
    /// Move the project to another folder, and let Git find its worktrees
    /// again, as Git tells its users to.
    fn moved(&self) -> PathBuf {
        let to = self.w.base.join("moved");
        fs::rename(&self.root, &to).unwrap();
        self.repair(&to);
        to
    }

    fn repair(&self, root: &Path) {
        let tree = self.tree();
        if tree.exists() {
            let repair = ["worktree", "repair", tree.to_str().unwrap()];
            self.w.git(root, &repair);
        }
    }

    /// Bring the workspace of a project that was moved to `root` from `state`
    /// to one that its other verbs go on from. What was begun in the repository
    /// at its old place is let go of, not finished.
    /// `None`: nothing is left of it.
    fn settles(&self, root: &Path, state: State) -> Option<State> {
        match state {
            State::Creating => {
                self.ok(root, &["ws", "new", "agent", "--abandon"]);
                return None;
            }
            State::Reclaiming => {
                // Git cannot read the tree in the trash, so it goes back.
                let reclaim = ["ws", "reclaim", "agent", "--yes", "--keep-branch"];
                assert_eq!(self.run(root, &[], &reclaim).code_word(), "ws/vcs-unknown");
                self.repair(root);
            }
            State::Quarantined => {
                self.ok(root, &["ws", "reclaim", "agent", "--move-back"]);
                self.repair(root);
            }
            State::Restoring => {
                self.ok(root, &["ws", "restore", "agent", "--abandon"]);
                // It leaves the tree that it had placed already.
                if self.tree().exists() {
                    fs::rename(self.tree(), self.w.base.join("placed")).unwrap();
                }
                return Some(State::Reclaimed);
            }
            settled => return Some(settled),
        }
        Some(State::Ready)
    }
}

#[test]
fn a_moved_project_keeps_its_workspaces_in_every_state() {
    for &state in STATES {
        let p = Project::with(&format!("moved-{state:?}"), Kind::Repository, state);
        let root = p.moved();
        let listed = p.ok(&root, &["ws", "list", "--json"]).json();
        let rows = get(&listed, &["workspaces"]).as_array().unwrap();
        assert_eq!(get(&rows[0], &["other_store"]).as_str(), None);
        if let Some(state) = p.settles(&root, state) {
            p.finishes_at(&root, state);
        }
    }
}

#[test]
fn a_project_made_anew_where_the_moved_one_was_changes_nothing_for_it() {
    let p = Project::with("moved-anew", Kind::Repository, State::Ready);
    let root = p.moved();
    let origin = p.w.base.join("origin.git");
    let at = p.root.to_str().unwrap();
    p.w.git(
        &p.w.base,
        &["clone", "-q", "-b", "main", origin.to_str().unwrap(), at],
    );
    p.ok(&p.root, &["init", "--project", "demo", "--root", at]);
    p.ok(&p.root, &["save", "--files", "--root", at]);
    p.ok(&p.root, &["ws", "new", "agent"]);
    p.finishes_at(&root, State::Ready);
}

/// The marker names the store that the project had before it was moved, which
/// is gone. The record names the one it has now.
#[test]
fn a_copy_of_a_moved_project_is_still_a_copy() {
    let reclaim = ["ws", "reclaim", "agent", "--yes", "--keep-branch"];
    for state in [State::Ready, State::Reclaimed] {
        let p = Project::with(&format!("moved-copied-{state:?}"), Kind::Repository, state);
        let root = p.moved();
        // Any verb that writes the record.
        if state == State::Ready {
            p.ok(&root, &["ws", "release", "agent"]);
        } else {
            p.ok(&root, &["ws", "restore", "agent", "--yes"]);
            p.ok(&root, &reclaim);
        }
        let copy = p.w.base.join("copy");
        copy_all(&root, &copy);
        let before = p.bytes();
        for verb in [&reclaim[..], &["ws", "restore", "agent", "--yes"]] {
            let out = p.run(&copy, &[], verb);
            let case = format!("{verb:?}: {}{}", out.stdout, out.stderr);
            let done = state == State::Reclaimed && verb[1] == "reclaim";
            let code = if done { "" } else { "ws/other-store" };
            assert_eq!(out.code_word(), code, "{case}");
            assert!(p.bytes() == before, "{case}");
        }
        p.finishes_at(&root, state);
    }
}

/// The first project was moved away, and a copy of it put where it was. The
/// workspaces were made for the store at that path, so they are the copy's, and
/// the moved one is told so. Moved to its place again it has them back.
#[test]
fn of_two_copies_in_use_the_one_at_the_first_path_has_the_workspaces() {
    let p = Project::with("moved-backup", Kind::Repository, State::Ready);
    let moved = p.moved();
    copy_all(&moved, &p.root);
    let save = ["ws", "save", "agent"];
    let out = p.run(&moved, &[], &save);
    assert_eq!(out.code_word(), "ws/other-store", "{}", out.stderr);
    p.ok(&p.root, &save);
    fs::rename(&p.root, p.w.base.join("aside")).unwrap();
    fs::rename(&moved, &p.root).unwrap();
    p.ok(&p.root, &save);
}
