//! A workspace that was reclaimed and is about to come back, in a folder of its
//! own, with or without Git: what the suites that kill and disturb a restore
//! start from (`ws_restore_states.rs`, `ws_restore_moved.rs`).

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use super::support::{project_snapshot, record_state, Entry};
use super::ws_sandbox::{git, repo, text, with_origin, write, Out, Sandbox};

pub fn said(out: &Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

pub struct Parked {
    pub sb: Sandbox,
    /// `ws/home/alpha`, where it was.
    pub tree: PathBuf,
    pub id: String,
    /// Its repository, when it was a linked worktree (branch `feature`).
    pub repo: Option<PathBuf>,
    work: Vec<(String, Entry)>,
}

impl Parked {
    pub fn new(tag: &str, with_git: bool) -> Parked {
        Parked::holding(tag, with_git, &[])
    }

    /// With these files in its tree, too.
    pub fn holding(tag: &str, with_git: bool, more: &[(&str, &str)]) -> Parked {
        let sb = Sandbox::new(tag);
        let tree = sb.ws_dir().join("home").join("alpha");
        let mut main = None;
        if with_git {
            let at = repo(&sb, "main");
            with_origin(&sb, &at, "main");
            std::fs::create_dir(tree.parent().unwrap()).unwrap();
            let target = tree.to_str().unwrap();
            git(&at, &["worktree", "add", "-q", "-b", "feature", target]);
            git(&tree, &["push", "-q", "origin", "feature"]);
            main = Some(at);
        }
        write(&tree, ".ckptignore", "target/\n");
        write(&tree, "owner.txt", "the owner's edit\n");
        write(&tree, "deep/er/more.md", "and the bread\n");
        for (path, body) in more {
            write(&tree, path, body);
        }
        let id = sb.adopt(&tree);
        Parked::reclaimed(sb, tree, id, main)
    }

    /// One that `ws new` made, from the project itself.
    pub fn made_by_ws_new(tag: &str) -> Parked {
        let sb = Sandbox::new(tag);
        let project = sb.project();
        write(&project, ".gitignore", ".checkpoints/\n.ckptignore\n");
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "-m", "one"]);
        with_origin(&sb, &project, "project");
        let tree = sb.ws_dir().join("home").join("alpha");
        std::fs::create_dir(tree.parent().unwrap()).unwrap();
        let path = tree.to_str().unwrap();
        let out = sb.ckpt(&["ws", "new", "alpha", "--path", path, "--json"]);
        assert_eq!(out.code, 0, "{}", said(&out));
        let doc = super::ws_sandbox::json(&out);
        let id = text(&doc, &["workspace", "workspace_id"]).to_string();
        write(&tree, "owner.txt", "the owner's edit\n");
        Parked::reclaimed(sb, tree, id, Some(project))
    }

    fn reclaimed(sb: Sandbox, tree: PathBuf, id: String, repo: Option<PathBuf>) -> Parked {
        let work = project_snapshot(&tree, &[]);
        let out = sb.ckpt(&["ws", "reclaim", &id, "--yes"]);
        assert_eq!(out.code, 0, "{}", said(&out));
        assert!(!tree.exists());
        Parked {
            sb,
            tree,
            id,
            repo,
            work,
        }
    }

    pub fn parent(&self) -> &Path {
        self.tree.parent().unwrap()
    }

    pub fn restore(&self, more: &[&str]) -> Out {
        self.sb
            .ckpt(&[&["ws", "restore", self.id.as_str()], more].concat())
    }

    /// `--yes` with `more`, killed at the seam `ws-restore:<seam>`.
    pub fn killed(&self, more: &[&str], seam: &str) {
        let args = [&["ws", "restore", self.id.as_str(), "--yes"], more].concat();
        let out = self.sb.ckpt_crash(&format!("ws-restore:{seam}"), &args);
        assert!(out.stdout.contains("CRASH-POINT"), "{seam}: {}", said(&out));
    }

    pub fn state(&self) -> String {
        record_state(&self.sb, &self.id)
    }

    /// The container of the last attempt.
    pub fn container(&self) -> PathBuf {
        let record = self.sb.record(&self.id);
        let staging = super::ws_sandbox::get(&record, &["restore", "staging"]);
        let last = staging.as_array().and_then(|all| all.last());
        PathBuf::from(last.and_then(|path| path.as_str()).expect("a container"))
    }

    pub fn is_whole(&self, tree: &Path, case: &str) {
        assert_eq!(project_snapshot(tree, &[]), self.work, "{case}");
    }

    /// It is ready at `at`, with every file.
    pub fn is_back_at(&self, at: &Path, case: &str) {
        let record = self.sb.record(&self.id);
        assert_eq!(text(&record, &["state"]), "ready", "{case}");
        assert_eq!(text(&record, &["path"]), at.to_str().unwrap(), "{case}");
        self.is_whole(at, case);
    }

    /// Reclaimed, with a rescue that comes back somewhere else.
    pub fn comes_back_elsewhere(&self, case: &str) {
        assert_eq!(self.state(), "reclaimed", "{case}");
        assert!(super::support::stamped(&self.sb, &self.id), "{case}");
        let at = self.sb.ws_dir().join("elsewhere");
        let to = at.to_str().unwrap();
        let out = self.restore(&["--files-only", "--to", to, "--yes"]);
        assert_eq!(out.code, 0, "{case}: {}", said(&out));
        self.is_back_at(&at, case);
    }

    /// The worktrees that Git knows, besides the repository's own.
    pub fn registered(&self) -> String {
        let repo = self.repo.as_ref().expect("a repository");
        let all = git(repo, &["worktree", "list", "--porcelain"]);
        all.split_once("\n\n")
            .map_or(String::new(), |(_, others)| others.to_string())
    }
}
