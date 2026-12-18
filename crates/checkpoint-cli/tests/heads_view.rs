//! `ckpt heads`: safety heads are hidden by default (and counted), workspace
//! heads show their workspace's name. Hiding is a view: `--all` and `--json`
//! list everything, and nothing about what `ckpt gc` keeps changes.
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
            "ckpt-heads-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj/src")).unwrap();
        let world = World {
            base: fs::canonicalize(&base).unwrap(),
        };
        fs::write(world.proj().join("README.md"), "the project\n").unwrap();
        fs::write(world.proj().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        assert_eq!(world.run(&["init", "--project", "demo"]).code, 0);
        let out = world.run(&["save"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        world
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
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

    /// A restore that replaces a changed file: it makes a `pre-load-*` rescue.
    fn with_a_rescue_head(tag: &str) -> World {
        let world = World::new(tag);
        fs::write(world.proj().join("README.md"), "edited since the save\n").unwrap();
        let out = world.run(&["load", "main", "--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        world
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .output();
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

#[test]
fn rescue_heads_are_hidden_by_default_counted_and_listed_by_all() {
    let w = World::with_a_rescue_head("hidden");
    let all = w.run(&["heads", "--all"]);
    assert_eq!(all.code, 0, "{}", all.stderr);
    assert!(all.stdout.contains("pre-load-"), "{}", all.stdout);
    assert!(!all.stdout.contains("hidden"), "{}", all.stdout);

    let out = w.run(&["heads"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("* main"), "{}", out.stdout);
    assert!(!out.stdout.contains("pre-load-"), "{}", out.stdout);
    let note = out.stdout.lines().last().unwrap();
    assert!(note.contains("1 safety head hidden"), "{note}");
    assert!(note.contains("ckpt heads --all"), "{note}");

    // The machine view is data, not a view: it lists everything.
    let json = w.run(&["heads", "--json"]);
    assert!(json.stdout.contains("pre-load-"), "{}", json.stdout);
}

#[test]
fn a_users_head_that_merely_looks_like_a_rescue_head_is_never_hidden() {
    let w = World::with_a_rescue_head("lookalike");
    let out = w.run(&["fork", "main", "pre-load-mine", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let out = w.run(&["heads"]);
    assert!(out.stdout.contains("pre-load-mine"), "{}", out.stdout);
    // Only the stamped one is hidden and counted.
    assert!(
        out.stdout.contains("1 safety head hidden"),
        "{}",
        out.stdout
    );
}

#[test]
fn a_store_with_no_rescue_heads_prints_no_note() {
    let w = World::new("plain");
    let out = w.run(&["heads"]);
    assert!(!out.stdout.contains("hidden"), "{}", out.stdout);
    assert_eq!(out.stdout.lines().count(), 1, "{}", out.stdout);
}

#[test]
fn a_workspace_head_shows_the_workspace_name_and_its_rescue_is_hidden_after_reclaim() {
    let w = World::new("ws");
    let tree = w.base.join("ws1");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(tree.join("src/lib.rs"), "pub fn ws() {}\n").unwrap();
    let adopt = w.run(&["ws", "adopt", tree.to_str().unwrap(), "--name", "agent-one"]);
    assert_eq!(adopt.code, 0, "{}{}", adopt.stdout, adopt.stderr);
    let save = w.run(&["ws", "save", "agent-one"]);
    assert_eq!(save.code, 0, "{}{}", save.stdout, save.stderr);

    let out = w.run(&["heads"]);
    let row = out
        .stdout
        .lines()
        .find(|l| l.contains("ws-"))
        .unwrap_or_else(|| panic!("no workspace row:\n{}", out.stdout));
    assert!(row.contains("(agent-one)"), "{row}");
    let id = row
        .split_whitespace()
        .find(|w| w.starts_with("ws-"))
        .unwrap();
    assert_eq!(id.len(), 19, "the full ws-... id stays in the row: {row}");

    // After a reclaim the workspace's head is its rescue: hidden, counted,
    // and still named when listed.
    let reclaim = w.run(&["ws", "reclaim", "agent-one", "--yes"]);
    assert_eq!(reclaim.code, 0, "{}{}", reclaim.stdout, reclaim.stderr);
    let out = w.run(&["heads"]);
    assert!(!out.stdout.contains("ws-"), "{}", out.stdout);
    assert!(
        out.stdout.contains("1 safety head hidden"),
        "{}",
        out.stdout
    );
    let all = w.run(&["heads", "--all"]);
    let row = all
        .stdout
        .lines()
        .find(|l| l.contains("ws-"))
        .expect("listed with --all");
    assert!(row.contains("(agent-one)"), "{row}");
}

fn rescue_name(w: &World) -> String {
    let out = w.run(&["heads", "--all", "--json"]);
    let doc = checkpoint_format::parse_json(&out.stdout).unwrap();
    doc.as_object()
        .and_then(|d| d.get("heads"))
        .and_then(|h| h.as_array())
        .unwrap()
        .iter()
        .filter_map(|h| h.as_object().unwrap().get("name").and_then(|n| n.as_str()))
        .find(|n| n.starts_with("pre-load-"))
        .expect("a rescue head")
        .to_string()
}

#[test]
fn the_current_head_is_never_hidden_even_when_it_is_a_rescue_head() {
    let w = World::with_a_rescue_head("current");
    let rescue = rescue_name(&w);
    let out = w.run(&["load", &rescue, "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let heads = w.run(&["heads"]);
    let row = heads
        .stdout
        .lines()
        .find(|l| l.contains(&rescue))
        .unwrap_or_else(|| {
            panic!(
                "the head the next save lands on is hidden:
{}",
                heads.stdout
            )
        });
    assert!(row.starts_with('*'), "{row}");
}

#[test]
fn a_rescue_head_that_was_saved_onto_is_never_hidden() {
    let w = World::with_a_rescue_head("moved");
    let rescue = rescue_name(&w);
    assert_eq!(w.run(&["load", &rescue, "--yes"]).code, 0);
    fs::write(
        w.proj().join("README.md"),
        "work done on the rescue head
",
    )
    .unwrap();
    let saved = w.run(&["save"]);
    assert_eq!(saved.code, 0, "{}{}", saved.stdout, saved.stderr);
    assert!(
        saved.stdout.contains(&format!("onto head {rescue}")),
        "{}",
        saved.stdout
    );
    // Back on main: the rescue head now holds someone's work.
    assert_eq!(w.run(&["load", "main", "--yes"]).code, 0);
    let heads = w.run(&["heads"]);
    assert!(
        heads.stdout.lines().any(|l| l.contains(&rescue)),
        "a head that was saved onto is hidden:
{}",
        heads.stdout
    );
}
