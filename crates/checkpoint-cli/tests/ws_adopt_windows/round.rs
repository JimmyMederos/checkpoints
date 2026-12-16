//! The whole way: a folder that ckpt did not make becomes a workspace, is
//! edited, saved and reclaimed, and comes back with the command that is
//! printed, byte for byte.

use super::*;

/// How a folder to adopt came to be.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Made {
    /// `git worktree add` of the project's repository.
    Worktree,
    /// A clone, with a repository of its own.
    Clone,
    /// A folder with no Git.
    Plain,
}

struct Round {
    sb: Sandbox,
    tree: PathBuf,
    id: String,
}

impl Round {
    /// Adopted and edited, with output that nothing saves.
    fn new(made: Made) -> Round {
        let sb = Sandbox::new("round O'Brien");
        let project = sb.project();
        write(&project, ".gitignore", "build/\n.checkpoints/\n");
        write(&project, ".ckptignore", "build/\n");
        write(&project, "src/main.rs", "fn main() {}\n");
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "-m", "one"]);
        let origin = ws_sandbox::with_origin(&sb, &project, "project");
        let tree = sb.ws_dir().join("by hand");
        let given = path_text(&tree);
        match made {
            Made::Worktree => {
                git(&project, &["worktree", "add", "-q", "--detach", given]);
            }
            Made::Clone => {
                git(&sb.0, &["clone", "-q", path_text(&origin), given]);
            }
            Made::Plain => {
                write(&tree, "src/main.rs", "fn main() {}\n");
                write(&tree, ".ckptignore", "build/\n");
            }
        }
        let doc = adopts(&sb, given);
        assert_eq!(text(&doc, &["action"]), "registered");
        let git_tree = (made != Made::Plain).then_some(true);
        assert_eq!(get(&doc, &["git_excluded"]).as_bool(), git_tree);
        let id = text(&doc, &["workspace", "workspace_id"]).to_string();
        write(&tree, "src/main.rs", "fn main() { /* edited */ }\n");
        write(&tree, "notes/todo.md", "remember the milk\n");
        std::fs::write(tree.join("notes/some data.bin"), [0, 159, 146, 150, 13, 10]).unwrap();
        write(&tree, "build/out.bin", &"z".repeat(40_000));
        Round { sb, tree, id }
    }

    fn state(&self) -> String {
        text(&self.sb.record(&self.id), &["state"]).to_string()
    }

    fn ok(&self, args: &[&str]) -> Out {
        let out = self.sb.ckpt(args);
        assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        out
    }

    /// What a checkpoint is for.
    fn work(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let all = everything(dir).into_iter();
        all.filter(|(path, entry)| {
            entry.0 == "file"
                && path != MARKER
                && ![".git", "build"].contains(&path.split('/').next().unwrap())
        })
        .map(|(path, entry)| (path, entry.3))
        .collect()
    }

    /// The command that a reclaim printed, with a folder filled in.
    fn comes_back(&self, said: &str, work: &BTreeMap<String, Vec<u8>>) {
        let command = said
            .split('`')
            .find(|part| part.starts_with("ckpt restore-files "))
            .unwrap_or_else(|| panic!("no way back in:\n{said}"));
        let target = self.sb.0.join("came back");
        std::fs::create_dir(&target).unwrap();
        let filled = path_text(&target).replace('\'', "''");
        let command = command
            .replace("<empty dir>", &filled)
            .replace("--dry-run", "--yes");
        let out = shell::pasted(&self.sb.0, &command);
        assert_eq!(out.code, 0, "{command}: {}{}", out.stdout, out.stderr);
        assert_eq!(&Round::work(&target), work);
    }
}

const ALL: [Made; 3] = [Made::Worktree, Made::Clone, Made::Plain];

#[test]
fn adopt_edit_save_reclaim_and_the_files_back() {
    for made in ALL {
        let r = Round::new(made);
        let saved = json(&r.ok(&["ws", "save", "by hand", "--json"]));
        assert_eq!(text(&saved, &["head"]), r.id, "{made:?}");
        // Something after the save too: the reclaim saves it.
        write(&r.tree, "notes/late.md", "after the save\n");
        let work = Round::work(&r.tree);
        let before = seen(&r.tree);
        let dry = r.ok(&["ws", "reclaim", "by hand", "--dry-run"]);
        unchanged(&seen(&r.tree), &before);
        assert!(!dry.stdout.contains("ws restore"), "{}", dry.stdout);
        let done = r.ok(&["ws", "reclaim", "by hand", "--yes"]);
        assert!(!r.tree.exists(), "{made:?}");
        assert_eq!(r.state(), "reclaimed");
        if made == Made::Worktree {
            let listed = git(&r.sb.project(), &["worktree", "list", "--porcelain"]);
            assert!(!listed.contains("by hand"), "{listed}");
        }
        r.comes_back(&done.stdout, &work);
        // The path is free, and a new folder there is a new workspace.
        write(&r.tree, "a.txt", "a\n");
        let again = adopts(&r.sb, path_text(&r.tree));
        assert_eq!(text(&again, &["action"]), "registered");
        assert_ne!(text(&again, &["workspace", "workspace_id"]), r.id);
    }
}

/// The same by a run that nobody watches: after a release, through quarantine,
/// back with `--move-back`, and through quarantine again to the end.
#[test]
fn the_same_through_stale_and_move_back() {
    for made in ALL {
        let r = Round::new(made);
        let args = [
            "ws", "reclaim", "--stale", "--yes", "--idle", "0s", "--json",
        ];
        let grace = [&args[..], &["--grace", "0s"]].concat();
        // Whatever its release says, it changed just now: without `--idle 0s`
        // nothing takes it.
        r.ok(&["ws", "release", "by hand"]);
        let early = r.sb.ckpt(&["ws", "reclaim", "--stale", "--yes", "--json"]);
        assert!(r.tree.exists(), "{}", early.stdout);
        let work = Round::work(&r.tree);
        r.ok(&grace);
        assert_eq!(r.state(), "quarantined", "{made:?}");
        r.ok(&["ws", "reclaim", "by hand", "--move-back"]);
        assert_eq!(r.state(), "ready");
        assert_eq!(Round::work(&r.tree), work);
        if made != Made::Plain {
            let status = git(&r.tree, &["status", "--porcelain"]);
            assert!(
                status.contains("src/main.rs") && !status.contains(MARKER),
                "{status}"
            );
        }
        r.ok(&grace);
        assert_eq!(r.state(), "quarantined");
        let done = r.ok(&["ws", "reclaim", "--stale", "--yes", "--purge-only"]);
        assert_eq!(r.state(), "reclaimed", "{}", done.stdout);
        assert!(!r.tree.exists());
        r.comes_back(&r.ok(&["ws", "reclaim", "by hand", "--yes"]).stdout, &work);
    }
}

/// The journal's number is written down at the end of an adopt, so a later run
/// can tell that the folder was left alone since: it is as idle as the adopt is
/// old, and no older, whatever the times of its files say.
#[test]
fn an_adopt_is_where_the_proof_of_idleness_begins() {
    let sb = Sandbox::new("round-idle");
    let tree = sb.tree("alpha");
    holder::set_all_times(&tree.join("src/lib.rs"), 130_000_000_000_000_000);
    adopts(&sb, path_text(&tree));
    let verdict = |idle: &str| {
        let out = sb.ckpt(&[
            "ws",
            "reclaim",
            "--stale",
            "--dry-run",
            "--json",
            "--idle",
            idle,
        ]);
        let doc = json(&out);
        let row = &get(&doc, &["workspaces"]).as_array().unwrap()[0];
        text(row, &["verdict"]).to_string()
    };
    assert_ne!(verdict("1h"), "candidate");
    std::thread::sleep(std::time::Duration::from_millis(2_500));
    assert_eq!(verdict("2s"), "candidate");
    // Its own writes count as the folder's: the adopt is the start, not the
    // last change before it.
    assert_ne!(verdict("1h"), "candidate");
    write(&tree, "src/lib.rs", "pub fn edited() {}\n");
    assert_ne!(verdict("2s"), "candidate");
}
