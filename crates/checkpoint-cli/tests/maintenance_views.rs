//! `ckpt gc` without `--yes` says plainly that it was a preview and what
//! `--yes` would do; `ckpt size-report` suggests `.ckptignore` lines only for
//! directories that look like build output, and says why.
#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

struct World {
    base: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-maint-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj")).unwrap();
        World {
            base: fs::canonicalize(&base).unwrap(),
        }
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn write(&self, rel: &str, bytes: usize) {
        let path = self.proj().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    fn run(&self, args: &[&str]) -> Out {
        let output = Command::new(BIN)
            .current_dir(self.proj())
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .output()
            .expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

#[test]
fn gc_without_yes_says_it_was_a_preview_and_what_yes_would_do() {
    let w = World::new("gc");
    w.write("a.txt", 10);
    assert_eq!(w.run(&["init", "--project", "demo"]).code, 0);
    assert_eq!(w.run(&["save"]).code, 0);
    let preview = w.run(&["gc"]);
    assert_eq!(preview.code, 0, "{}", preview.stderr);
    let lines: Vec<&str> = preview.stdout.lines().collect();
    assert!(
        lines[0].starts_with("PREVIEW: nothing was deleted"),
        "{}",
        preview.stdout
    );
    assert!(lines[0].contains("ckpt gc --yes"), "{}", preview.stdout);
    let last = lines.last().unwrap();
    assert!(
        last.contains("`ckpt gc --yes`") && last.contains("would free nothing"),
        "{last}"
    );
    assert!(preview
        .stdout
        .contains("Nothing was deleted: this was only a preview."));
    // --dry-run is the same thing said twice; the old wording is gone.
    assert!(
        !preview.stdout.contains("NOTHING WAS COLLECTED"),
        "{}",
        preview.stdout
    );
    // --yes is a collection, not a preview.
    let real = w.run(&["gc", "--yes"]);
    assert_eq!(real.code, 0, "{}", real.stderr);
    assert!(!real.stdout.contains("PREVIEW"), "{}", real.stdout);
}

#[test]
fn size_report_suggests_only_build_output_and_says_why() {
    let w = World::new("size");
    w.write("src/main.rs", 4_000);
    w.write("docs/guide.md", 5_000);
    w.write("data/rows.csv", 6_000);
    w.write("target/debug/app", 9_000);
    w.write("node_modules/left-pad/index.js", 2_000);
    w.write("big.bin", 100);

    let out = w.run(&["size-report", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = checkpoint_format::parse_json(&out.stdout).unwrap();
    let object = doc.as_object().unwrap();
    let suggested: Vec<(String, String)> = object
        .get("suggestions")
        .and_then(|s| s.as_array())
        .unwrap()
        .iter()
        .map(|row| {
            let row = row.as_object().unwrap();
            (
                row.get("pattern")
                    .and_then(|p| p.as_str())
                    .unwrap()
                    .to_string(),
                row.get("reason")
                    .and_then(|p| p.as_str())
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    let patterns: Vec<&str> = suggested.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(patterns, vec!["target/", "node_modules/"], "{suggested:?}");
    for (pattern, reason) in &suggested {
        assert!(reason.len() > 15, "{pattern}: {reason}");
        assert!(
            !reason.contains("largest directories"),
            "{pattern}: size alone is not a reason: {reason}"
        );
    }
    assert!(suggested[0].1.contains("Cargo"), "{:?}", suggested[0]);
    // The size table still lists every directory, source included.
    let listed: Vec<&str> = object
        .get("directories")
        .and_then(|d| d.as_array())
        .unwrap()
        .iter()
        .map(|row| {
            row.as_object()
                .unwrap()
                .get("path")
                .and_then(|p| p.as_str())
                .unwrap()
        })
        .collect();
    for dir in ["src", "docs", "data", "target", "node_modules"] {
        assert!(listed.contains(&dir), "{dir} missing from {listed:?}");
    }

    let text = w.run(&["size-report"]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    let suggestions: Vec<&str> = text
        .stdout
        .lines()
        .skip_while(|l| !l.starts_with("Candidates"))
        .collect();
    assert!(!suggestions.is_empty(), "{}", text.stdout);
    let block = suggestions.join("\n");
    assert!(
        block.contains("target/") && block.contains("Cargo"),
        "{block}"
    );
    assert!(block.contains("node_modules/"), "{block}");
    assert!(
        !block.contains("src/") && !block.contains("docs/") && !block.contains("data/"),
        "{block}"
    );
    assert!(block.contains("NOT applied"), "{block}");
}

#[test]
fn size_report_with_nothing_that_looks_like_build_output_says_so() {
    let w = World::new("size-none");
    w.write("src/main.rs", 4_000);
    w.write("docs/guide.md", 5_000);
    let text = w.run(&["size-report"]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(!text.stdout.contains("Candidates"), "{}", text.stdout);
    assert!(
        text.stdout.contains("looks like build output"),
        "{}",
        text.stdout
    );
    let json = w.run(&["size-report", "--json"]);
    assert!(
        json.stdout.contains("\"suggestions\": []"),
        "{}",
        json.stdout
    );
}
