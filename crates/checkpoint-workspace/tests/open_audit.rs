//! On Windows an open, a delete or a rename of a file can wait for ever for a
//! program that has a lease on it (`checkpoint_fs::wait_limit`, docs/HAZARDS.md
//! W41). Opens through a `RootedDir` are safe by construction. A direct
//! `std::fs` one is not: it goes through `wait_limit::bounded`, or says in a
//! `waits:` comment, on the line or just above it, why it waits for nobody.
//!
//! The scan reads lines, not Rust: it is a tripwire for the usual spellings,
//! not a proof. Test modules and files are skipped (see `source_audit`), and
//! so is what never runs on Windows ([`NOT_ON_WINDOWS`]).

use std::path::Path;

mod source_audit;
use source_audit::{rust_files, unexplained_lines};

/// Below `crates/`: files and folders whose direct opens Windows never makes.
/// One that begins to run there comes off this list.
const NOT_ON_WINDOWS: &[(&str, &str)] = &[
    ("checkpoint-holder-scan/", "reads /proc, Linux only"),
    ("checkpoint-fs/src/cap_impl.rs", "the Linux backend"),
    ("checkpoint-fs/src/std_impl.rs", "the Unix backend"),
    ("checkpoint-fs/src/mounts.rs", "reads /proc"),
    ("checkpoint-workspace/src/activity.rs", "reads /proc"),
    ("checkpoint-workspace/src/session.rs", "reads /proc"),
    (
        "checkpoint-workspace/src/recycle/",
        "`ws new --recycle` is refused on Windows",
    ),
    (
        "checkpoint-workspace/src/restore/",
        "`ws restore` is refused on Windows",
    ),
    (
        "checkpoint-workspace/src/starter.rs",
        "`ws run` is refused on Windows",
    ),
    (
        "checkpoint-cli/src/ws_stale_verbs/",
        "`ws reclaim --stale` is refused on Windows",
    ),
    ("checkpoint-store/src/lock/owner.rs", "reads /proc and /etc"),
    ("checkpoint-cli/src/discover.rs", "reads the passwd file"),
];
const REASONS: &[&str] = &["waits:", "wait_limit::bounded(", "/proc/", "cfg(unix)"];

/// A direct open, delete or rename, however `fs` and `File` are imported.
fn direct_open(code: &str) -> bool {
    const CALLS: &[&str] = &[
        "fs::read(",
        "fs::read_to_string(",
        "fs::write(",
        "fs::copy(",
        "fs::rename(",
        "fs::remove_file(",
        "fs::remove_dir(",
        "fs::remove_dir_all(",
        "fs::hard_link(",
        "File::open(",
        "File::create(",
        "File::create_new(",
        "File::options(",
        "OpenOptions::new(",
    ];
    CALLS.iter().any(|call| {
        code.match_indices(call).any(|(at, _)| {
            // Not `rustix::fs::rename(` or `MyFile::open(`.
            let before = code[..at].trim_end_matches("std::");
            !before.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == ':')
                || before.ends_with("fs::")
        })
    })
}

fn unexplained(text: &str) -> Vec<usize> {
    unexplained_lines(text, REASONS, direct_open)
}

#[test]
fn every_direct_open_that_runs_on_windows_is_bounded_or_says_why_not() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).unwrap() {
        let source = entry.unwrap().path().join("src");
        if source.is_dir() {
            rust_files(&source, &mut files);
        }
    }
    assert!(files.len() > 200, "found only {} source files", files.len());
    let mut found = Vec::new();
    for file in &files {
        let name = file.strip_prefix(crates).unwrap();
        let name = name.to_str().unwrap().replace('\\', "/");
        if NOT_ON_WINDOWS
            .iter()
            .any(|(skip, _)| name.starts_with(skip))
        {
            continue;
        }
        let text = std::fs::read_to_string(file).unwrap();
        found.extend(
            unexplained(&text)
                .iter()
                .map(|line| format!("{name}:{line}")),
        );
    }
    assert!(
        found.is_empty(),
        "a direct open, delete or rename that could wait for ever on Windows: use a RootedDir, \
         `checkpoint_fs::wait_limit::bounded`, or a `waits:` comment that says why it cannot:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_audit_sees_a_direct_open_and_accepts_a_reason() {
    for raw in [
        "let a = std::fs::read(path)?;",
        "fs::read_to_string(p)",
        "let f = File::open(p)?;",
        "std::fs::File::open(p)",
        "std::fs::OpenOptions::new()",
        "let mut o = OpenOptions::new();",
        "let _ = std::fs::remove_file(&lock);",
        "std::fs::rename(&a, &b)?;",
    ] {
        assert_eq!(unexplained(raw), vec![1], "{raw}");
    }
    for fine in [
        "wait_limit::bounded(|| std::fs::read(path))?",
        "checkpoint_fs::wait_limit::bounded(|| {\n    std::fs::OpenOptions::new()\n",
        "// waits: no, attributes only\nlet f = File::open(p)?;",
        "rustix::fs::open(p)",
        "std::fs::read_dir(p)",
        "std::fs::metadata(p)",
        "let s = \"std::fs::read(p)\";",
        "#[cfg(test)]\nmod tests {\n    std::fs::read(p);\n}\n",
    ] {
        assert!(unexplained(fine).is_empty(), "{fine}");
    }
}
