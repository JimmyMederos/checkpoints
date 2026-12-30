//! `ckpt --help`, `ckpt help <command>` and `ckpt <command> --help`, through
//! the real binary. The pages themselves are checked against the code in
//! `help.rs`'s unit tests (every command the dispatcher runs has one, every
//! flag a command reads is on its page); here the doors are checked.

use std::path::Path;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn scratch(tag: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!("ckpt-help-{tag}-{}", std::process::id()));
    let _ = checkpoint_testdir::remove_tree(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    checkpoint_testdir::TestDir::adopt(dir)
}

fn run(cwd: &Path, args: &[&str]) -> Out {
    let output = Command::new(BIN)
        .current_dir(cwd)
        .args(args)
        .env("HOME", cwd)
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .output()
        .expect("spawn ckpt");
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn scoped_purge_is_documented_and_parsed_only_on_linux() {
    let dir = scratch("purge-pick");
    let help = run(&dir, &["help", "ws", "reclaim"]);
    assert_eq!(help.code, 0, "{}", help.stderr);
    assert_eq!(help.stdout.contains("--pick"), cfg!(target_os = "linux"));

    // No platform may silently fall back to a store-wide purge.
    let out = run(
        &dir,
        &[
            "ws",
            "reclaim",
            "--stale",
            "--purge-only",
            "--pick",
            "bad",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(out.code, 2, "{} {}", out.stdout, out.stderr);
    let expected = if cfg!(target_os = "linux") {
        "cli/usage"
    } else {
        "cli/unknown-flag"
    };
    assert!(out.stdout.contains(expected), "{}", out.stdout);
    assert!(out.stdout.contains("--pick"), "{}", out.stdout);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn every_command_has_a_page_behind_all_three_doors_and_asking_writes_nothing() {
    let dir = scratch("doors");
    let names = checkpoint_cli::help::command_names();
    assert!(names.len() >= 29, "{names:?}");
    for name in names {
        let words: Vec<&str> = name.split(' ').collect();
        let heading = format!("ckpt {name} - ");

        let mut flag_form = words.clone();
        flag_form.push("--help");
        let a = run(&dir, &flag_form);
        assert_eq!(a.code, 0, "{name} --help: {}", a.stderr);
        assert!(a.stderr.is_empty(), "{name}: {}", a.stderr);
        assert!(a.stdout.starts_with(&heading), "{name}: {}", a.stdout);
        assert!(
            a.stdout.contains("Usage:") && a.stdout.contains("Examples:"),
            "{name}"
        );

        let mut help_form = vec!["help"];
        help_form.extend(&words);
        let b = run(&dir, &help_form);
        assert_eq!(b.code, 0, "help {name}: {}", b.stderr);
        assert_eq!(b.stdout, a.stdout, "{name}: the two doors disagree");

        // A page is shorter than a screen or two.
        assert!(
            a.stdout.lines().count() <= 60,
            "{name}: {} lines",
            a.stdout.lines().count()
        );
    }
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "asking for help created something"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_overview_is_short_grouped_by_task_and_names_every_command() {
    let dir = scratch("overview");
    let flag = run(&dir, &["--help"]);
    let word = run(&dir, &["help"]);
    let bare = run(&dir, &[]);
    assert_eq!((flag.code, word.code, bare.code), (0, 0, 0));
    assert_eq!(flag.stdout, word.stdout);
    assert_eq!(flag.stdout, bare.stdout);
    let text = &flag.stdout;
    assert!(text.starts_with("ckpt"), "{text}");
    assert!(
        text.lines().count() <= 45,
        "{} lines:\n{text}",
        text.lines().count()
    );
    for group in [
        "Save and inspect:",
        "Travel and restore:",
        "Workspaces",
        "Store maintenance:",
    ] {
        assert!(text.contains(group), "no group {group}:\n{text}");
    }
    for name in checkpoint_cli::help::command_names() {
        if !name.starts_with("ws ") {
            assert!(text.contains(name), "overview omits {name}:\n{text}");
        }
    }
    assert!(text.contains("ckpt help ws"), "{text}");
    // The exit codes and the safety habit stay in front of everyone.
    assert!(
        text.contains("--dry-run") && text.contains("--yes"),
        "{text}"
    );
    assert!(text.contains("4 store busy"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_workspace_overview_and_the_options_page_exist() {
    let dir = scratch("ws");
    let ws = run(&dir, &["ws", "--help"]);
    assert_eq!(ws.code, 0, "{}", ws.stderr);
    for sub in [
        "status", "adopt", "list", "save", "run", "release", "reclaim",
    ] {
        assert!(
            ws.stdout.contains(&format!("ckpt ws {sub}")),
            "{}",
            ws.stdout
        );
    }
    assert_eq!(run(&dir, &["help", "ws"]).stdout, ws.stdout);
    let options = run(&dir, &["help", "options"]);
    assert_eq!(options.code, 0, "{}", options.stderr);
    for needle in [
        "--store",
        "--json",
        "--lock-timeout",
        "CKPT_LOCK_TIMEOUT",
        "--project",
        "4 store busy",
    ] {
        assert!(
            options.stdout.contains(needle),
            "options page omits {needle}:\n{}",
            options.stdout
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_command_is_a_usage_error_at_every_door() {
    let dir = scratch("unknown");
    for args in [
        vec!["help", "bogus"],
        vec!["bogus", "--help"],
        vec!["ws", "bogus", "--help"],
        vec!["help", "ws", "bogus"],
    ] {
        let out = run(&dir, &args);
        assert_eq!(out.code, 2, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [cli/unknown-command]"),
            "{args:?}: {}",
            out.stderr
        );
        assert!(out.stdout.is_empty(), "{args:?}: {}", out.stdout);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn help_with_json_is_one_document() {
    let dir = scratch("json");
    for args in [vec!["help", "--json"], vec!["save", "--help", "--json"]] {
        let out = run(&dir, &args);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let doc = checkpoint_format::parse_json(&out.stdout).expect("one JSON document");
        let usage = doc
            .as_object()
            .and_then(|d| d.get("usage"))
            .and_then(|u| u.as_str())
            .expect("a usage string");
        assert!(usage.starts_with("ckpt"), "{usage}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_destructive_commands_document_the_dry_run_first_habit() {
    let dir = scratch("always-first");
    for name in ["restore-files", "load", "take"] {
        let page = run(&dir, &["help", name]).stdout;
        assert!(
            page.lines()
                .any(|l| l.contains("--dry-run") && l.contains("# ALWAYS FIRST")),
            "{name} must show --dry-run as the first step:\n{page}"
        );
    }
    let page = run(&dir, &["help", "restore-files"]).stdout;
    // What it deletes and where the safety copy goes are on the page.
    assert!(
        page.contains("DELETED") && page.contains("pre-restore-"),
        "{page}"
    );
    let page = run(&dir, &["help", "load"]).stdout;
    assert!(
        page.contains("pre-load-") && page.contains("DELETES"),
        "{page}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
