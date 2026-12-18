//! A schema 1.x store with real saves in it, for the `ckpt upgrade` tests.
//!
//! The store is minted by the library's legacy initialiser (the engine can no
//! longer mint one through the CLI) and then written to by the real `ckpt
//! save`, which writes loose objects only into a 1.x store, exactly as the
//! engine that made such stores did.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ws_sandbox::{write, Out, BIN};

pub const SMALL: &[(&str, &str)] = &[
    ("a.txt", "alpha upgrade payload\n"),
    ("b.txt", "bravo upgrade payload\n"),
    ("sub/c.txt", "charlie upgrade payload\n"),
    ("sub/d.txt", "delta upgrade payload\n"),
];

/// 1 MiB or more: stays loose in every 2.x store.
pub fn large() -> String {
    "L".repeat(1_100_000)
}

pub struct Legacy {
    pub dir: PathBuf,
}

impl Legacy {
    /// A 1.x store with two saves (so two records, and an edited file).
    pub fn new(tag: &str) -> Legacy {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-upgrade-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("project")).unwrap();
        let world = Legacy { dir };
        checkpoint_store::init_store_legacy_loose(&world.store(), "demo", "demo", || {
            1_787_000_000_000
        })
        .unwrap();
        for (path, body) in SMALL {
            write(&world.project(), path, body);
        }
        write(&world.project(), "big.bin", &large());
        assert_eq!(world.ckpt(&["save", "--files", "--root", "."]).code, 0);
        write(
            &world.project(),
            "a.txt",
            "alpha, edited before the second save\n",
        );
        assert_eq!(world.ckpt(&["save", "--files", "--root", "."]).code, 0);
        world
    }

    pub fn project(&self) -> PathBuf {
        self.dir.join("project")
    }

    pub fn store(&self) -> PathBuf {
        self.project().join(".checkpoints")
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(self.project())
            .args(args)
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
            .env_remove("CHECKPOINT_CRASH_AT")
            .env_remove("CKPT_LOCK_TIMEOUT");
        command
    }

    pub fn ckpt(&self, args: &[&str]) -> Out {
        out(self.command(args))
    }

    pub fn ckpt_crash(&self, seam: &str, args: &[&str]) -> Out {
        let mut command = self.command(args);
        command
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam);
        out(command)
    }

    pub fn schema(&self) -> String {
        let text = fs::read_to_string(self.store().join("store.json")).unwrap();
        let value = checkpoint_format::parse_json(&text).unwrap();
        value
            .as_object()
            .and_then(|o| o.get("schema_version"))
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string()
    }

    /// Loose object files, split at the pack limit: `(small, large)`.
    pub fn loose(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut small = Vec::new();
        let mut large = Vec::new();
        let objects = self.store().join("objects");
        for shard in fs::read_dir(&objects).unwrap().flatten() {
            let name = shard.file_name().to_string_lossy().into_owned();
            if name == "pack" || !shard.path().is_dir() {
                continue;
            }
            for object in fs::read_dir(shard.path()).unwrap().flatten() {
                let len = object.metadata().unwrap().len();
                if len < checkpoint_cas::pack::PACK_OBJECT_LIMIT {
                    small.push(object.path());
                } else {
                    large.push(object.path());
                }
            }
        }
        small.sort();
        large.sort();
        (small, large)
    }

    pub fn packs(&self) -> Vec<PathBuf> {
        let dir = self.store().join("objects/pack");
        let mut packs: Vec<PathBuf> = fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "pack"))
                    .collect()
            })
            .unwrap_or_default();
        packs.sort();
        packs
    }

    /// `verify` says INTACT and `prove` brings the head back, hash for hash.
    pub fn assert_valid(&self, what: &str) {
        let verify = self.ckpt(&["verify"]);
        assert!(
            verify.code == 0 && verify.stdout.contains("INTACT"),
            "{what}: verify exit {}:\n{}{}",
            verify.code,
            verify.stdout,
            verify.stderr
        );
        let prove = self.ckpt(&["prove", "--no-tree"]);
        assert!(
            prove.code == 0 && prove.stdout.contains("PROVED"),
            "{what}: prove exit {}:\n{}{}",
            prove.code,
            prove.stdout,
            prove.stderr
        );
    }
}

fn out(mut command: Command) -> Out {
    let output = command.output().expect("spawn ckpt");
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

impl Drop for Legacy {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.dir);
    }
}

pub fn files_in(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}
