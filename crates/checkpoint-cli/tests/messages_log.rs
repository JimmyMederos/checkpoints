//! `ckpt save -m <message>`, and the readable `ckpt log` / `ckpt show`.
//!
//! A message is stored on the record, so it is part of what the record's id
//! hashes: editing it afterwards is damage, not a typo fix.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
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
            "ckpt-msg-{tag}-{}-{}",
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
        fs::write(world.proj().join("src/main.rs"), "fn main() {}\n").unwrap();
        let out = world.run(&["init", "--project", "demo"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        world
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn run_at(&self, now: Option<f64>, args: &[&str]) -> Out {
        let mut command = Command::new(BIN);
        command
            .current_dir(self.proj())
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS");
        if let Some(now) = now {
            command.env("CHECKPOINT_RS_NOW_MS", format!("{now}"));
        }
        let output = command.output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn run(&self, args: &[&str]) -> Out {
        self.run_at(None, args)
    }

    fn heads(&self) -> String {
        self.run(&["heads", "--json"]).stdout
    }

    /// Epoch milliseconds of the newest record, plus `hours`.
    fn now_after_newest(&self, hours: f64) -> f64 {
        let out = self.run(&["show", "--json"]);
        let doc = checkpoint_format::parse_json(&out.stdout).unwrap();
        let ts = doc
            .as_object()
            .and_then(|d| d.get("record"))
            .and_then(|r| r.as_object())
            .and_then(|r| r.get("ts"))
            .and_then(|t| t.as_str())
            .expect("record ts")
            .to_string();
        checkpoint_format::parse_iso_ms_utc(&ts).expect("iso ts") as f64 + hours * 3_600_000.0
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

fn find_record_file(store: &Path, needle: &str) -> PathBuf {
    let mut stack = vec![store.join("records")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            } else if fs::read_to_string(entry.path()).is_ok_and(|text| text.contains(needle)) {
                return entry.path();
            }
        }
    }
    panic!("no record holds {needle:?}");
}

#[test]
fn a_message_is_shown_by_log_and_show_and_the_log_line_is_readable() {
    let w = World::new("shown");
    let first = w.run(&["save", "-m", "before the refactor"]);
    assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
    fs::write(w.proj().join("README.md"), "changed\n").unwrap();
    let second = w.run(&["save"]);
    assert_eq!(second.code, 0, "{}{}", second.stdout, second.stderr);

    let now = w.now_after_newest(3.0);
    let log = w.run_at(Some(now), &["log"]);
    assert_eq!(log.code, 0, "{}", log.stderr);
    let lines: Vec<&str> = log.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", log.stdout);
    // Newest first: the unmessaged save, one file changed.
    let id_of = |line: &str| line.split_whitespace().next().unwrap().to_string();
    assert_eq!(id_of(lines[0]).len(), 8, "{}", lines[0]);
    assert!(lines[0].contains("3h ago"), "{}", lines[0]);
    assert!(lines[0].contains("(main)"), "{}", lines[0]);
    assert!(lines[0].contains("1 file changed"), "{}", lines[0]);
    // The first save names its message and says it was the first of three files.
    assert!(lines[1].contains("first save, 3 files"), "{}", lines[1]);
    assert!(lines[1].ends_with("before the refactor"), "{}", lines[1]);
    assert!(
        !lines[1].contains("(main)"),
        "only the tip carries the head: {}",
        lines[1]
    );

    let show = w.run(&["show", &id_of(lines[1])]);
    assert_eq!(show.code, 0, "{}", show.stderr);
    assert!(
        show.stdout
            .lines()
            .any(|l| l == "message: before the refactor"),
        "{}",
        show.stdout
    );
    let plain = w.run(&["show", &id_of(lines[0])]);
    assert!(!plain.stdout.contains("message:"), "{}", plain.stdout);
}

#[test]
fn log_json_carries_a_message_only_where_there_is_one() {
    let w = World::new("json");
    assert_eq!(w.run(&["save", "-m", "kept"]).code, 0);
    fs::write(w.proj().join("README.md"), "changed\n").unwrap();
    assert_eq!(w.run(&["save"]).code, 0);
    let out = w.run(&["log", "--json"]);
    let doc = checkpoint_format::parse_json(&out.stdout).unwrap();
    let entries = doc
        .as_object()
        .and_then(|d| d.get("entries"))
        .and_then(|e| e.as_array())
        .unwrap();
    assert_eq!(entries.len(), 2);
    let message = |i: usize| entries[i].as_object().unwrap().get("message").cloned();
    assert_eq!(message(0), None, "a save without a message adds no key");
    assert_eq!(message(1), Some(checkpoint_format::JsonValue::from("kept")));
}

#[test]
fn the_message_is_part_of_the_record_so_editing_it_is_damage() {
    let w = World::new("tamper");
    assert_eq!(w.run(&["save", "-m", "original words"]).code, 0);
    assert_eq!(w.run(&["verify"]).code, 0);
    let file = find_record_file(&w.proj().join(".checkpoints"), "original words");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replace("original words", "edited  words!")).unwrap();
    let out = w.run(&["verify"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("DAMAGED"), "{}", out.stdout);
}

#[test]
fn bad_messages_are_refused_before_anything_is_saved() {
    let w = World::new("bad");
    let before = w.heads();
    let too_long = "x".repeat(1001);
    let cases: Vec<(Vec<&str>, &str, i32)> = vec![
        (vec!["save", "-m", " "], "cli/usage", 2),
        (
            vec!["save", "-m", "a\u{1b}[31mb"],
            "save/message-control-characters",
            1,
        ),
        (vec!["save", "-m", &too_long], "save/message-too-long", 1),
        // Format and separator characters reorder or hide text on a terminal.
        (
            vec!["save", "-m", "gnp\u{202e}txt.exe"],
            "save/message-control-characters",
            1,
        ),
        (
            vec!["save", "-m", "a\u{2066}b\u{2069}"],
            "save/message-control-characters",
            1,
        ),
        (
            vec!["save", "-m", "zero\u{200b}width"],
            "save/message-control-characters",
            1,
        ),
        (
            vec!["save", "-m", "line\u{2028}sep"],
            "save/message-control-characters",
            1,
        ),
        (
            vec!["save", "-m", "para\u{2029}sep"],
            "save/message-control-characters",
            1,
        ),
        (
            vec!["save", "-m", "\u{feff}bom"],
            "save/message-control-characters",
            1,
        ),
        (
            vec!["save", "-m", "tag\u{e0041}"],
            "save/message-control-characters",
            1,
        ),
        (
            vec!["save", "-m", "del\u{7f}ete"],
            "save/message-control-characters",
            1,
        ),
        (vec!["save", "-m"], "cli/flag-missing-value", 2),
        (
            vec!["save", "-m", "--allow-unchanged"],
            "cli/flag-missing-value",
            2,
        ),
    ];
    for (args, code, exit) in cases {
        let out = w.run(&args);
        assert_eq!(out.code, exit, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with(&format!("REFUSED [{code}]")),
            "{args:?}: {}",
            out.stderr
        );
    }
    assert_eq!(w.heads(), before, "a refused save moved a head");
    // Joiners are text, not controls: emoji sequences (ZWJ), Persian and Indic
    // words (ZWNJ), direction marks beside Hebrew/Arabic, and soft hyphens.
    for text in [
        "family \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}",
        "\u{645}\u{6CC}\u{200C}\u{62E}\u{648}\u{627}\u{647}\u{645} \u{62F}\u{627}\u{646}\u{644}\u{648}\u{62F}",
        "\u{915}\u{94D}\u{200D}\u{937} \u{200E}\u{5E9}\u{5DC}\u{5D5}\u{5DD}\u{200F}",
        "co\u{AD}operate",
    ] {
        let out = w.run(&["save", "-m", text, "--allow-unchanged"]);
        assert_eq!(out.code, 0, "{text:?}: {}{}", out.stdout, out.stderr);
        let show = w.run(&["show"]);
        assert!(show.stdout.contains(&format!("message: {text}")), "{text:?}: {}", show.stdout);
    }
    // Ordinary text in any script is fine.
    let out = w.run(&[
        "save",
        "-m",
        "caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{1f642}",
        "--allow-unchanged",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    // A multi-line message is fine and stays multi-line in `show`.
    let out = w.run(&["save", "-m", "line one\nline two", "--allow-unchanged"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let show = w.run(&["show"]);
    assert!(
        show.stdout.contains("message: line one\n         line two"),
        "{}",
        show.stdout
    );
    let log = w.run(&["log"]);
    assert_eq!(log.stdout.lines().count(), 6, "{}", log.stdout);
    assert!(
        log.stdout.lines().next().unwrap().ends_with("line one ..."),
        "{}",
        log.stdout
    );
}

#[test]
fn a_message_on_a_save_that_writes_nothing_says_it_was_not_recorded() {
    let w = World::new("unchanged");
    assert_eq!(w.run(&["save"]).code, 0);
    let out = w.run(&["save", "-m", "lost words"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("nothing changed since"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("the message was not recorded"),
        "{}",
        out.stdout
    );
    // With --allow-unchanged the checkpoint is written and carries it.
    let out = w.run(&["save", "-m", "kept words", "--allow-unchanged"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(w.run(&["log"]).stdout.contains("kept words"));
}

#[test]
fn records_from_stores_that_never_had_messages_still_read() {
    // The conformance fixtures were written before messages existed.
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../checkpoint-conformance/fixtures/scoped-save");
    let w = World::new("old");
    let copy = w.base.join("old-store");
    let status = Command::new("cp")
        .arg("-a")
        .arg(&fixture)
        .arg(&copy)
        .status()
        .unwrap();
    assert!(status.success());
    let out = w.run(&["--store", copy.to_str().unwrap(), "log", "--all"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!out.stdout.trim().is_empty());
    for line in out.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let first = line.split_whitespace().next().unwrap();
        assert!(
            first.len() >= 8 || line.contains("history") || line.contains("stopped"),
            "{line}"
        );
    }
    assert_eq!(w.run(&["--store", copy.to_str().unwrap(), "show"]).code, 0);
}
