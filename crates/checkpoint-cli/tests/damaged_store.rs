//! A store whose config is damaged is a damaged store, not "no store here":
//! each verb names the file and points away from `ckpt init`. Verify reports
//! damage (exit 1), and the other verbs refuse to open the store (exit 3).
//!
//! Damage in the history is another thing: today's files can still be saved.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct World {
    base: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        let base = std::env::temp_dir().join(format!("ckpt-damaged-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj/src")).unwrap();
        let w = World {
            base: fs::canonicalize(&base).unwrap(),
        };
        fs::write(w.proj().join("a.txt"), "a\n").unwrap();
        assert_eq!(w.run(&w.proj(), &["init", "--project", "p"]).0, 0);
        assert_eq!(w.run(&w.proj(), &["save"]).0, 0);
        w
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn config(&self) -> PathBuf {
        self.proj().join(".checkpoints/store.json")
    }

    /// `ckpt` in the project, which must succeed; its output.
    fn ok(&self, args: &[&str]) -> String {
        let (code, stdout, stderr) = self.run(&self.proj(), args);
        assert_eq!(code, 0, "{args:?}: {stdout}{stderr}");
        stdout
    }

    /// Change `a.txt`, save it, and return the new checkpoint's id.
    fn save(&self, content: &str) -> String {
        fs::write(self.proj().join("a.txt"), content).unwrap();
        self.ok(&["save"]);
        self.tip()
    }

    fn tip(&self) -> String {
        let shown = self.ok(&["show", "--json"]);
        let value = checkpoint_format::parse_json(&shown).unwrap();
        let record = value.as_object().unwrap().get("record").unwrap();
        let id = record.as_object().unwrap().get("id").unwrap();
        id.as_str().unwrap().to_string()
    }

    /// The record still parses and no longer is what its id says.
    fn damage_record(&self, id: &str) {
        let records = self.proj().join(".checkpoints/records");
        let file = records.join(&id[..2]).join(format!("{id}.json"));
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("\"ts\":\"2", "\"ts\":\"3")).unwrap();
        assert_ne!(fs::read_to_string(&file).unwrap(), text);
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> (i32, String, String) {
        let output = Command::new(BIN)
            .current_dir(cwd)
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .output()
            .unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

const VERBS: &[&[&str]] = &[
    &["heads"],
    &["verify"],
    &["log"],
    &["show"],
    &["journal"],
    &["graph"],
    &["save"],
    &["gc"],
    &["gc", "--yes"],
    &["undo"],
    &["fork", "main", "x", "--yes"],
    &["load", "main", "--yes"],
    &["ids"],
];

#[test]
fn a_damaged_config_is_never_reported_as_no_store_by_any_verb() {
    let w = World::new("config");
    let good = fs::read(w.config()).unwrap();
    for damage in [
        b"{".to_vec(),
        b"[]".to_vec(),
        b"\"text\"".to_vec(),
        b"null".to_vec(),
        b"{}".to_vec(),
        Vec::new(),
        b"{\"project_id\": 7}".to_vec(),
    ] {
        fs::write(w.config(), &damage).unwrap();
        for args in VERBS {
            // From the project, and from a subdirectory that finds it.
            for cwd in [w.proj(), w.proj().join("src")] {
                let (code, stdout, stderr) = w.run(&cwd, args);
                let what = format!(
                    "{:?} {args:?} from {}: {stdout}{stderr}",
                    String::from_utf8_lossy(&damage),
                    cwd.display()
                );
                let (expected_exit, expected_code) = if args[0] == "verify" {
                    (1, "verify/damaged-store-config")
                } else {
                    (3, "store/config-unreadable")
                };
                assert_eq!(code, expected_exit, "{what}");
                assert!(
                    stderr.starts_with(&format!("REFUSED [{expected_code}]")),
                    "{what}"
                );
                assert!(stderr.contains("store.json"), "{what}");
                assert!(!stderr.contains("init"), "{what}");
                assert!(!stderr.contains("no store here"), "{what}");
            }
        }
        // The machine envelope says the same.
        let (code, stdout, _) = w.run(&w.proj(), &["heads", "--json"]);
        assert_eq!(code, 3, "{stdout}");
        assert!(
            stdout.contains("\"code\": \"store/config-unreadable\""),
            "{stdout}"
        );
        assert!(stdout.contains("\"exit\": 3"), "{stdout}");
    }
    // The damage was only ever in the file; mend it and the store is back.
    fs::write(w.config(), &good).unwrap();
    assert_eq!(w.run(&w.proj(), &["heads"]).0, 0);
}

#[test]
fn a_dot_checkpoints_without_a_config_is_damaged_too_and_the_nearest_one_wins() {
    let w = World::new("missing");
    // Removed config.
    let good = fs::read(w.config()).unwrap();
    fs::remove_file(w.config()).unwrap();
    let (code, stdout, stderr) = w.run(&w.proj().join("src"), &["heads"]);
    assert_eq!(code, 3, "{stdout}{stderr}");
    assert!(
        stderr.starts_with("REFUSED [store/config-unreadable]"),
        "{stderr}"
    );
    assert!(
        stderr.contains("store.json") && !stderr.contains("init"),
        "{stderr}"
    );
    fs::write(w.config(), &good).unwrap();
    // An empty nearer .checkpoints is not skipped for the good outer one.
    fs::create_dir_all(w.proj().join("src/.checkpoints")).unwrap();
    let (code, stdout, stderr) = w.run(&w.proj().join("src"), &["save"]);
    assert_eq!(code, 3, "{stdout}{stderr}");
    assert!(
        stderr.starts_with("REFUSED [store/config-unreadable]"),
        "{stderr}"
    );
    assert!(stderr.contains("src/.checkpoints"), "{stderr}");
}

#[test]
fn a_store_that_does_not_exist_still_says_to_init() {
    let w = World::new("absent");
    let empty = w.base.join("home/elsewhere");
    fs::create_dir_all(&empty).unwrap();
    let (code, _, stderr) = w.run(&empty, &["heads"]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.starts_with("REFUSED [cli/no-project]"), "{stderr}");
    assert!(stderr.contains("ckpt init"), "{stderr}");
    let (code, _, stderr) = w.run(&empty, &["heads", "--store", "nowhere"]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("ckpt init"), "{stderr}");
}

#[test]
fn a_damaged_old_record_stops_no_save_and_log_and_heads_show_it() {
    let w = World::new("old-record");
    let old = w.save("one\n");
    w.save("two\n");
    w.save("three\n");
    w.ok(&["fork", "main", "other", "--yes"]);
    w.damage_record(&old);

    let new = w.save("four\n");
    let log = w.ok(&["log"]);
    let lines: Vec<&str> = log.lines().collect();
    assert!(lines[0].starts_with(&new[..8]), "{log}");
    assert_eq!(
        lines[3],
        format!("{}  DAMAGED (record/id-mismatch)", &old[..8]),
        "{log}"
    );
    assert!(log.contains("ckpt verify"), "{log}");
    let json = w.ok(&["log", "--json"]);
    assert!(json.contains("\"stop_reason\": \"damaged\""), "{json}");
    assert!(json.contains("\"complete\": false"), "{json}");

    let heads = w.ok(&["heads"]);
    assert!(heads.contains("* main"), "{heads}");
    assert!(heads.contains("size unknown"), "{heads}");
    let (code, stdout, _) = w.run(&w.proj(), &["verify"]);
    assert_eq!(code, 1, "{stdout}");
    assert!(stdout.contains(&old[..12]), "{stdout}");
}

/// Whichever old record is damaged, the next saves are made: on a head that
/// was only saved onto, and on one that `undo` moved back.
#[test]
fn no_old_record_stops_a_save_also_on_a_rewound_head() {
    for back in 1..=3 {
        for rewind in [false, true] {
            let w = World::new(&format!("old-{back}-{rewind}"));
            let mut saves = vec![w.tip()];
            for content in ["one\n", "two\n", "three\n", "four\n"] {
                saves.push(w.save(content));
            }
            if rewind {
                w.ok(&["undo"]);
                saves.pop();
            }
            w.damage_record(&saves[saves.len() - 1 - back]);
            w.save("five\n");
            w.save("six\n");
            let rescues = w.ok(&["heads", "--all"]).matches("pre-main-").count();
            assert_eq!(rescues, usize::from(rewind), "back {back}");
        }
    }
}

/// `undo` moved the head off a checkpoint that is damaged now. Whether that
/// was a rewind cannot be told from it, so the next save keeps it a name.
#[test]
fn a_damaged_checkpoint_that_undo_left_keeps_a_head() {
    let w = World::new("left-behind");
    w.save("one\n");
    let left = w.save("two\n");
    w.ok(&["undo"]);
    w.damage_record(&left);
    w.save("three\n");
    w.save("four\n");
    let heads = w.ok(&["heads", "--json"]);
    assert_eq!(heads.matches("\"name\": \"pre-main-").count(), 1, "{heads}");
    assert!(heads.contains(&left), "{heads}");
}

/// The commands between backticks in a message, without `ckpt`.
fn commands(message: &str) -> Vec<Vec<String>> {
    message
        .split('`')
        .skip(1)
        .step_by(2)
        .filter_map(|command| command.strip_prefix("ckpt "))
        .map(|command| command.split(' ').map(str::to_string).collect())
        .collect()
}

/// The current checkpoint itself is damaged: a save has no parent to name.
/// It refuses, and the commands it prints save the files and keep the rest.
#[test]
fn a_damaged_current_checkpoint_refuses_with_commands_that_save_the_files() {
    let w = World::new("tip-record");
    let kept = w.save("one\n");
    let tip = w.save("two\n");
    w.damage_record(&tip);
    fs::write(w.proj().join("a.txt"), "today\n").unwrap();
    for args in [
        &["save"][..],
        &["save", "--root", ".", "--store", ".checkpoints"],
    ] {
        let (code, _, stderr) = w.run(&w.proj(), args);
        assert_eq!(code, 1, "{stderr}");
        assert!(stderr.contains("[record/id-mismatch]"), "{stderr}");
        assert!(stderr.contains("Nothing was saved"), "{stderr}");
    }
    let (_, _, stderr) = w.run(&w.proj(), &["save"]);
    let way_out = commands(&stderr);
    assert_eq!(way_out.len(), 2, "{stderr}");
    for command in &way_out {
        let args: Vec<&str> = command.iter().map(String::as_str).collect();
        w.ok(&args);
    }
    assert_eq!(fs::read(w.proj().join("a.txt")).unwrap(), b"today\n");
    let log = w.ok(&["log"]);
    assert!(log.lines().nth(1).unwrap().starts_with(&kept[..8]), "{log}");
    // The damaged line keeps its head, and the list is not lost with it.
    let heads = w.ok(&["heads"]);
    let main = heads.lines().find(|line| line.contains(" main ")).unwrap();
    assert!(main.contains("damaged"), "{heads}");
}

/// The same where nothing older can be read.
#[test]
fn a_damaged_only_checkpoint_refuses_with_commands_that_save_the_files() {
    let w = World::new("only-record");
    w.damage_record(&w.tip());
    fs::write(w.proj().join("a.txt"), "today\n").unwrap();
    let (code, _, stderr) = w.run(&w.proj(), &["save"]);
    assert_eq!(code, 1, "{stderr}");
    let way_out = commands(&stderr);
    assert_eq!(way_out[0], ["delete", "main", "--force"], "{stderr}");
    w.ok(&["delete", "main", "--force"]);
    w.ok(&["save"]);
    assert!(w.ok(&["log"]).contains("first save"));
}

#[test]
fn a_damaged_journal_line_stops_no_save_and_every_view_says_so() {
    let w = World::new("journal-line");
    w.save("one\n");
    w.save("two\n");
    let journal = w.proj().join(".checkpoints/journal.jsonl");
    let text = fs::read_to_string(&journal).unwrap();
    let damaged = text.replacen("\"seq\":2", "\"seq\"2", 1);
    assert_ne!(text, damaged);
    fs::write(&journal, &damaged).unwrap();

    fs::write(w.proj().join("a.txt"), "three\n").unwrap();
    let saved = w.ok(&["save"]);
    assert!(
        saved.contains("!! the journal has 1 damaged line (2)"),
        "{saved}"
    );
    // Also a save with nothing to write.
    let unchanged = w.ok(&["save"]);
    assert!(unchanged.contains("nothing changed"), "{unchanged}");
    assert!(
        unchanged.contains("!! the journal has 1 damaged line"),
        "{unchanged}"
    );
    let after = fs::read_to_string(&journal).unwrap();
    assert!(after.starts_with(&damaged), "nothing is taken out: {after}");

    let shown = w.ok(&["journal"]);
    assert!(shown.contains("INCOMPLETE: line 2"), "{shown}");
    assert!(w.ok(&["journal", "--json"]).contains("\"damaged_lines\""));
    let (code, _, stderr) = w.run(&w.proj(), &["gc", "--yes"]);
    assert_ne!(code, 0);
    assert!(stderr.contains("journal/torn-interior"), "{stderr}");
    assert!(stderr.contains("`ckpt gc` does not run"), "{stderr}");
}
