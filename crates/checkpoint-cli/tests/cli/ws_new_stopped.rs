//! A `ws new agent` that was killed at one of its steps, and what its test asks
//! of it. The test file has `support` and `advised` beside this.

use std::path::PathBuf;

use checkpoint_format::{JsonObject, JsonValue};

use super::advised::advised;
use super::support::{get, snapshot, text, Out, World};

pub const MARKER: &str = ".checkpoint-workspace";

pub fn said(out: &Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

/// A `ws new agent` that was killed, and where its parts are.
pub struct Stopped {
    pub w: World,
    pub commit: String,
    pub target: PathBuf,
    pub container: PathBuf,
    pub private: PathBuf,
}

impl Stopped {
    pub fn at(tag: &str, seam: &str, flags: &[&str]) -> Stopped {
        Stopped::in_world(World::new(tag), seam, flags)
    }

    pub fn in_world(w: World, seam: &str, flags: &[&str]) -> Stopped {
        let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
        let out = w.ckpt_crash(
            &format!("ws-new:{seam}"),
            &[&["ws", "new", "agent"], flags].concat(),
        );
        assert!(out.stdout.contains("CRASH-POINT"), "{seam}: {}", said(&out));
        let record = w.records().pop().expect("a record");
        Stopped {
            commit,
            target: PathBuf::from(text(&record, &["path"])),
            container: PathBuf::from(text(&record, &["create", "staging"])),
            private: PathBuf::from(text(&record, &["create", "register", "private"])),
            w,
        }
    }

    pub fn tree(&self) -> PathBuf {
        self.container.join("tree")
    }

    /// Change the `create` part of the record.
    pub fn edit_record(&self, change: impl FnOnce(&mut JsonObject)) {
        let record = self.w.records().pop().expect("a record");
        let id = text(&record, &["workspace_id"]).to_string();
        let file = self.w.store().join("workspaces").join(format!("{id}.json"));
        let mut create = get(&record, &["create"]).clone().into_object().unwrap();
        change(&mut create);
        let mut record = record.into_object().unwrap();
        record.set("create", JsonValue::Object(create));
        let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(record)).unwrap();
        std::fs::write(file, bytes).unwrap();
    }

    /// The machine was restarted since: what was not flushed can be torn.
    pub fn in_an_earlier_boot(&self) {
        self.edit_record(|create| create.set("boot_id", JsonValue::from("an-earlier-boot")));
    }

    pub fn run(&self, flag: &str) -> Out {
        self.w.ckpt(&["ws", "new", "agent", flag])
    }

    pub fn goes_on(&self) -> String {
        let out = self.run("--continue");
        assert_eq!(out.code, 0, "{}", said(&out));
        assert_eq!(self.state().as_deref(), Some("ready"), "{}", said(&out));
        self.nothing_left();
        out.stdout
    }

    pub fn refuses(&self, code: &str) -> String {
        let record = self.w.records();
        let out = self.run("--continue");
        let all = said(&out);
        // What cannot be told has an exit code of its own.
        let exit = if code == "ws/cannot-tell" { 3 } else { 1 };
        assert_eq!(out.code, exit, "{all}");
        assert_eq!(out.code_word(), code, "{all}");
        assert_eq!(self.w.records(), record, "the record is as it was: {all}");
        // What it says goes on from here, in the words of a command.
        let next = advised(&all, "--abandon");
        assert_eq!(next.len(), 1, "{all}");
        for removes in ["Remove-Item", "rm -rf"] {
            assert!(!all.contains(removes), "{all}");
        }
        all
    }

    /// `--abandon`, as the refusals print it.
    pub fn lets_go(&self) -> String {
        let out = self.run("--abandon");
        let all = said(&out);
        assert_eq!(out.code, 0, "{all}");
        assert_eq!(self.state(), None, "{all}");
        self.no_lock(&all);
        all
    }

    pub fn state(&self) -> Option<String> {
        let records = self.w.records();
        records
            .first()
            .map(|record| text(record, &["state"]).to_string())
    }

    pub fn no_lock(&self, all: &str) {
        let list = self
            .w
            .git(&self.w.proj(), &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("locked"), "{list}: {all}");
    }

    /// The private folders are gone, and so is the lock.
    pub fn nothing_left(&self) {
        assert!(!self.container.exists());
        assert!(!self.private.exists());
        self.no_lock("");
    }

    /// The target holds git's own checkout, clean, on the branch.
    pub fn is_exact(&self) {
        assert_eq!(
            snapshot(&self.target),
            self.w.git_checkout_snapshot(&self.commit)
        );
        let git = |args: &[&str]| self.w.git(&self.target, args);
        assert_eq!(git(&["status", "--porcelain"]), "");
        assert_eq!(git(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/agent");
        assert_eq!(git(&["rev-parse", "HEAD"]).trim(), self.commit);
    }

    pub fn has_branch(&self) -> bool {
        !self
            .w
            .git(&self.w.proj(), &["branch", "--list", "agent"])
            .is_empty()
    }
}
