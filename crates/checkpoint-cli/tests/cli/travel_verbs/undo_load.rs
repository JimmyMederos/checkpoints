//! `undo` after a `load`: no file changes, and the copy that is named is the
//! one that very load made, or none.

use std::path::PathBuf;
use std::process::Command;

use checkpoint_format::JsonValue;

use super::support::{run, tree_bytes, TempDir};

const LOAD: [&str; 4] = ["load", "old", "--yes", "--confirm-unusual"];

struct Project {
    _temp: TempDir,
    dir: PathBuf,
}

/// Head `old` has `one` in `a.txt`, head `main` has `two`, and the directory
/// has work that no checkpoint holds.
fn project(tag: &str) -> Project {
    let temp = TempDir::new(tag);
    // A quote and a space: the command goes through a shell.
    let project = Project {
        dir: temp.0.join("it's mine"),
        _temp: temp,
    };
    std::fs::create_dir_all(&project.dir).unwrap();
    project.write("one\n");
    project.ckpt(&["init", "--project", "p"]);
    project.ckpt(&["save"]);
    project.ckpt(&["fork", "main", "old", "--yes"]);
    project.write("two\n");
    project.ckpt(&["save"]);
    project.write("unsaved\n");
    project
}

impl Project {
    fn write(&self, text: &str) {
        std::fs::write(self.dir.join("a.txt"), text).unwrap();
    }

    fn read(&self) -> String {
        std::fs::read_to_string(self.dir.join("a.txt")).unwrap()
    }

    fn ckpt(&self, args: &[&str]) -> String {
        let out = run(&self.dir, args);
        assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        out.stdout
    }

    /// Runs `args` and has it die at `seam`.
    fn dies_at(&self, seam: &str, args: &[&str]) {
        let out = Command::new(env!("CARGO_BIN_EXE_ckpt"))
            .args(args)
            .current_dir(&self.dir)
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{seam} was not reached");
    }

    /// `undo --json`: the command it names, and why there is none.
    fn undo(&self) -> (Option<String>, Option<String>) {
        let doc = checkpoint_format::parse_json(self.ckpt(&["undo", "--json"]).trim()).unwrap();
        let doc = doc.as_object().unwrap();
        assert_eq!(doc.get("command"), Some(&JsonValue::from("load")));
        assert_eq!(doc.get("files_changed"), Some(&JsonValue::Bool(false)));
        let told = doc.get("before_load").unwrap().as_object().unwrap();
        let text = |key: &str| told.get(key).unwrap().as_str().map(str::to_string);
        assert_eq!(text("checkpoint").is_some(), text("command").is_some());
        (text("command"), text("reason"))
    }
}

/// Runs `command` with `more` after it, from another directory, as pasted.
#[cfg(unix)]
fn pasted(project: &Project, command: &str, more: &str) -> (i32, String) {
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_ckpt"))
        .parent()
        .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new("sh")
        .args(["-c", &format!("{command}{more}")])
        .current_dir(project.dir.parent().unwrap())
        .env("PATH", path)
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

#[test]
fn undo_of_a_load_says_the_files_stay_and_its_command_brings_them_back() {
    let project = project("undo-load-files");
    // Two rounds: the second load has its own copy.
    for round in 0..2 {
        project.write(&format!("unsaved {round}\n"));
        project.ckpt(&LOAD);
        let said = project.ckpt(&["undo"]);
        assert!(said.contains("files were not changed"), "{said}");
        assert_eq!(project.read(), "one\n");
        let command = said
            .split('`')
            .find(|part| part.starts_with("ckpt restore-files"))
            .unwrap_or_else(|| panic!("no command: {said}"));
        // Pasted at once it shows the plan, and an edit made since stays.
        assert!(!command.contains("--yes"), "{command}");
        assert!(said.contains("--yes"), "{said}");
        #[cfg(unix)]
        {
            project.write("edited after the undo\n");
            let before = tree_bytes(&project.dir);
            let (code, plan) = pasted(&project, command, "");
            assert!(code == 1 && plan.contains("a.txt"), "{code}: {plan}");
            assert_eq!(tree_bytes(&project.dir), before);
            let (code, done) = pasted(&project, command, " --yes");
            assert_eq!(code, 0, "{done}");
            assert_eq!(project.read(), format!("unsaved {round}\n"));
        }
        // The next save goes where it went before the load.
        let said = project.ckpt(&["save", "--allow-unchanged"]);
        assert!(said.contains("onto head main"), "{said}");
    }
    assert!(project
        .ckpt(&["help", "undo"])
        .contains("FILES ARE NOT CHANGED"));
}

#[test]
fn a_load_that_saved_nothing_names_no_other_copy() {
    // A user's own head with such a name, saved onto just before.
    let project = project("undo-load-own-head");
    project.ckpt(&["fork", "main", "pre-load-mine", "--yes"]);
    project.ckpt(&["load", "pre-load-mine", "--yes"]);
    project.write("mine\n");
    project.ckpt(&["save"]);
    std::fs::remove_file(project.dir.join("a.txt")).unwrap();
    project.ckpt(&LOAD);
    let (command, reason) = project.undo();
    assert_eq!(command, None);
    assert!(reason.unwrap().contains("held no files"));
    // The copy of an earlier load that never came to change a file: its row
    // is the one before the next load's.
    let project = self::project("undo-load-aborted");
    let signal = project.dir.with_file_name("signal");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(LOAD)
        .current_dir(&project.dir)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "restore:rescued-before-intent")
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", signal.with_extension("never"))
        .spawn()
        .unwrap();
    for _ in 0..2000 {
        if signal.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let paused = signal.exists();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(paused, "the load did not come to its rescue");
    std::fs::remove_file(project.dir.join("a.txt")).unwrap();
    project.ckpt(&LOAD);
    let (command, reason) = project.undo();
    assert_eq!(command, None);
    assert!(reason.unwrap().contains("held no files"));
}

#[test]
fn a_load_that_was_continued_names_the_copy_from_before_it_began() {
    let project = project("undo-load-continued");
    let before = tree_bytes(&project.dir)
        .into_iter()
        .find(|(name, _)| name == "a.txt");
    project.dies_at("restore:mid-write", &LOAD);
    // Two passes, each with a copy of its own of what it found.
    project.write("half way\n");
    let go_on = ["load", "--continue", "--yes", "--confirm-unusual"];
    project.dies_at("restore:mid-write", &go_on);
    project.write("half way again\n");
    project.ckpt(&go_on);
    let (command, _) = project.undo();
    let command = command.expect("a command");
    #[cfg(unix)]
    {
        let (code, said) = pasted(&project, &command, " --yes");
        assert_eq!(code, 0, "{said}");
        assert_eq!(project.read().as_bytes(), before.unwrap().1);
    }
    #[cfg(not(unix))]
    assert!(command.starts_with("ckpt restore-files ") && before.is_some());
}

#[test]
fn a_load_whose_copy_is_not_recorded_or_gone_says_so() {
    let project = project("undo-load-unrecorded");
    project.ckpt(&LOAD);
    // The row as ckpt 0.1.1 wrote it.
    let journal = project.dir.join(".checkpoints/journal.jsonl");
    let text = std::fs::read_to_string(&journal).unwrap();
    let old: String = text
        .lines()
        .map(|line| {
            let mut row = checkpoint_format::parse_json(line).unwrap();
            if let JsonValue::Object(row) = &mut row {
                row.remove("files_before");
            }
            checkpoint_format::canonical::stringify_json(&row).unwrap() + "\n"
        })
        .collect();
    assert_ne!(old, text);
    std::fs::write(&journal, old).unwrap();
    let (command, reason) = project.undo();
    assert_eq!(command, None);
    assert!(reason.unwrap().contains("ckpt heads --all"));
}
