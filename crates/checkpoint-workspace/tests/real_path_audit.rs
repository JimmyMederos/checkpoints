//! Every raw `canonicalize` in the workspace and CLI sources either goes
//! through `checkpoint_fs::ntfs::real_path` (plain on Windows, compared with
//! `same_path` / `path_within`) or says why not in a `real-path:` comment on
//! the line or just above it (docs/HAZARDS.md W31). On Windows the raw call
//! answers `\\?\C:\...`, in the case and long names found on disk; comparing
//! that with a recorded or typed path byte for byte missed a store inside a
//! tree, and refused every git tree as a subdirectory of itself.
//!
//! Test modules are skipped: an inline `mod … {` under a `cfg` naming `test`, and everything
//! after it, and files named `tests.rs` or under a `tests` directory.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "tests") {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs")
            && path
                .file_name()
                .is_some_and(|n| n != "tests.rs" && !n.to_string_lossy().ends_with("_tests.rs"))
        {
            out.push(path);
        }
    }
}

fn raw_call(line: &str) -> bool {
    let code = line.split("//").next().unwrap_or("");
    code.contains("fs::canonicalize(") || code.contains(".canonicalize()")
}

/// The unexplained raw calls in `text`, as line numbers.
fn unexplained(text: &str) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let test_cfg = trimmed.starts_with("#[cfg(")
            && trimmed
                .trim_start_matches("#[cfg(")
                .split(['(', ',', ')', ' '])
                .any(|w| w == "test");
        if test_cfg
            && lines
                .get(at + 1)
                .is_some_and(|next| next.trim_start().starts_with("mod ") && next.ends_with('{'))
        {
            break;
        }
        if !raw_call(line) {
            continue;
        }
        let explained = lines[at.saturating_sub(3)..=at]
            .iter()
            .any(|l| l.contains("real-path:"));
        if !explained {
            out.push(at + 1);
        }
    }
    out
}

#[test]
fn every_raw_canonicalize_goes_through_the_helper_or_says_why_not() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for name in ["checkpoint-workspace", "checkpoint-cli"] {
        rust_files(&crates.join(name).join("src"), &mut files);
    }
    assert!(files.len() > 50, "found only {} source files", files.len());
    let mut found = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for line in unexplained(&text) {
            found.push(format!("{}:{line}", file.display()));
        }
    }
    assert!(
        found.is_empty(),
        "raw canonicalize without `checkpoint_fs::ntfs::real_path` or a `real-path:` \
         comment:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_audit_sees_a_raw_call_and_accepts_a_reason() {
    assert_eq!(unexplained("let a = std::fs::canonicalize(p);\n"), vec![1]);
    assert_eq!(unexplained("let a = p.canonicalize().unwrap();\n"), vec![1]);
    assert!(unexplained("// real-path: why\nlet a = std::fs::canonicalize(p);\n").is_empty());
    assert!(unexplained("let a = checkpoint_fs::ntfs::real_path(p);\n").is_empty());
    assert!(unexplained("let a = canonicalize_plain(p);\n").is_empty());
    assert!(unexplained("#[cfg(test)]\nmod tests {\n    fs::canonicalize(p);\n}\n").is_empty());
    assert!(
        unexplained("#[cfg(all(test, unix))]\nmod tests {\n    fs::canonicalize(p);\n}\n")
            .is_empty()
    );
    // A `cfg(test)` module declared elsewhere is not a test region here.
    assert_eq!(
        unexplained("#[cfg(test)]\nmod sync_tests;\nfs::canonicalize(p);\n"),
        vec![3]
    );
}
