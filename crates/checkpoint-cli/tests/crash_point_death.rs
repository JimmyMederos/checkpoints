//! An armed crash point kills `ckpt` with SIGKILL, not abort().
//!
//! abort() dumps core, and where core dumps are piped to a crash reporter
//! (apport, systemd-coredump) each crash point would start a helper running
//! as root. The holder scan cannot inspect it, so the crash suites' recovery
//! steps answered "cannot tell" on such machines. `ckpt` installs
//! `checkpoint_fs::process::die_without_core` as the crash points' death.
#![cfg(unix)]

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn ckpt(home: &PathBuf, proj: &PathBuf, args: &[&str], crash_at: Option<&str>) -> Output {
    let mut command = Command::new(BIN);
    command
        .current_dir(proj)
        .args(args)
        .env("HOME", home)
        .env("PWD", proj)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
        .env_remove("CHECKPOINT_CRASH_AT");
    if let Some(seam) = crash_at {
        command
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam);
    }
    command.output().expect("spawn ckpt")
}

#[test]
fn an_armed_crash_point_kills_ckpt_with_sigkill() {
    let base = std::env::temp_dir().join(format!("ckpt-crash-death-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let scratch = Scratch(base);
    let home = scratch.0.join("home");
    let proj = home.join("proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("README.md"), "the project\n").unwrap();

    let out = ckpt(&home, &proj, &["init", "--project", "demo"], None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let seam = "save:record-written-head-unmoved";
    let out = ckpt(&home, &proj, &["save"], Some(seam));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("CRASH-POINT {seam}")),
        "the crash point was not reached: {stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.signal(),
        Some(9),
        "ckpt must die by SIGKILL at {seam}, got {}",
        out.status
    );
    assert!(!out.status.core_dumped(), "no core may be dumped");
}

#[test]
fn an_unchanged_save_reports_and_repairs_its_interrupted_journal() {
    let base = std::env::temp_dir().join(format!("ckpt-save-journal-retry-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let scratch = Scratch(base);
    let home = scratch.0.join("home");
    let proj = home.join("proj");
    let store = scratch.0.join("store");
    let store_arg = store.to_str().unwrap();
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("README.md"), "first version\n").unwrap();
    let init = ckpt(
        &home,
        &proj,
        &["init", "--store", store_arg, "--project", "demo"],
        None,
    );
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let save = [
        "save",
        "--store",
        store_arg,
        "--root",
        proj.to_str().unwrap(),
        "--files",
        "--json",
    ];
    let seam = "save:head-moved-journal-unwritten";
    let interrupted = ckpt(&home, &proj, &save, Some(seam));
    assert!(String::from_utf8_lossy(&interrupted.stdout).contains(seam));
    assert_eq!(interrupted.status.signal(), Some(9));

    let retried = ckpt(&home, &proj, &save, None);
    let stdout = String::from_utf8_lossy(&retried.stdout);
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert!(stdout.contains("\"unchanged\": true"), "{stdout}");
    assert!(stdout.contains("save/journal-repaired"), "{stdout}");
    let journal = store.join("journal.jsonl");
    let row = fs::read_to_string(&journal).unwrap();
    assert_eq!(row.lines().count(), 1);

    let repeated = ckpt(&home, &proj, &save, None);
    let stdout = String::from_utf8_lossy(&repeated.stdout);
    assert!(
        repeated.status.success(),
        "{}",
        String::from_utf8_lossy(&repeated.stderr)
    );
    assert!(stdout.contains("\"unchanged\": true"), "{stdout}");
    assert!(!stdout.contains("save/journal-repaired"), "{stdout}");
    assert_eq!(fs::read_to_string(journal).unwrap(), row);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn repeating_the_forced_save_after_journal_sync_failure_repairs_the_original_row() {
    assert_forced_save_after_journal_sync_failure(None);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_different_forced_save_repairs_the_original_and_records_its_own_message() {
    assert_forced_save_after_journal_sync_failure(Some("new message"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_forced_save_after_journal_sync_failure(new_message: Option<&str>) {
    use checkpoint_format::{parse_json, JsonValue};
    use checkpoint_fs::directory_sync_test::{with_write_fault, WritePhase};

    let scratch = Scratch(std::env::temp_dir().join(format!(
        "ckpt-forced-save-retry-{}-{}",
        std::process::id(),
        new_message.is_some()
    )));
    let home = scratch.0.join("home");
    let proj = home.join("proj");
    let store = scratch.0.join("store");
    let store_arg = store.to_str().unwrap();
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("README.md"), "first version\n").unwrap();
    let init = ckpt(
        &home,
        &proj,
        &["init", "--store", store_arg, "--project", "demo"],
        None,
    );
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    let save = [
        "save",
        "--store",
        store_arg,
        "--root",
        proj.to_str().unwrap(),
        "--files",
        "--allow-unchanged",
        "--json",
        "--message",
        "original message",
    ];
    let argv = save.map(str::to_owned);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let status = with_write_fault("journal.jsonl", WritePhase::FileSync, || {
        checkpoint_cli::run_with(&argv, &mut stdout, &mut stderr)
    });
    assert_ne!(status, 0);
    let refusal = String::from_utf8(stdout).unwrap();
    assert!(refusal.contains("Retry the same save"), "{refusal}");
    let head_path = store.join("heads/main.json");
    let original = fs::read_to_string(&head_path).unwrap();
    let journal_path = store.join("journal.jsonl");
    match fs::read_to_string(&journal_path) {
        Ok(journal) => assert!(journal.is_empty()),
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
    }

    let mut retry = save;
    if let Some(message) = new_message {
        *retry.last_mut().unwrap() = message;
    }
    let retried = ckpt(&home, &proj, &retry, None);
    let output = String::from_utf8_lossy(&retried.stdout);
    assert!(
        retried.status.success(),
        "{output}{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert!(output.contains("save/journal-repaired"), "{output}");
    let current = fs::read_to_string(head_path).unwrap();
    let journal = fs::read_to_string(journal_path).unwrap();
    let rows: Vec<_> = journal
        .lines()
        .map(|line| parse_json(line).unwrap())
        .collect();
    assert_eq!(
        rows.len(),
        if new_message.is_some() { 2 } else { 1 },
        "{output}"
    );
    let row = &rows[0];
    let original = parse_json(&original).unwrap();
    let get = |value: &JsonValue, key| value.as_object().unwrap().get(key).unwrap().clone();
    let named = get(&get(row, "forward"), "heads");
    assert_eq!(
        get(&get(&named, "main"), "checkpoint_id"),
        get(&original, "checkpoint_id")
    );
    let current = parse_json(&current).unwrap();
    if let Some(message) = new_message {
        let id = get(&current, "checkpoint_id");
        assert_ne!(id, get(&original, "checkpoint_id"));
        let records = checkpoint_history::records::RecordStoreReader::new(store.join("records"));
        let record = records
            .read(&checkpoint_format::RecordId::new(id.as_str().unwrap()).unwrap())
            .unwrap();
        assert_eq!(
            record.value().get("message").and_then(JsonValue::as_str),
            Some(message)
        );
        let named = get(&get(&rows[1], "forward"), "heads");
        assert_eq!(get(&get(&named, "main"), "checkpoint_id"), id);
    } else {
        assert_eq!(current, original);
    }
}
