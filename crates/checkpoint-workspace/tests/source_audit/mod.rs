//! Reading the workspace's own sources line by line, for the audits that hold
//! a rule no type can: a call is made through its helper, or says why not.

use std::path::{Path, PathBuf};

/// Every source file below `dir`, without those that are tests.
pub fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|n| n != "tests" && !n.to_string_lossy().ends_with("_tests"))
            {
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

/// The code of a line, before any `//` comment, without string literals.
fn code_of(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                chars.next();
            }
            '"' => quoted = !quoted,
            '/' if !quoted && chars.peek() == Some(&'/') => break,
            _ if quoted => {}
            _ => out.push(c),
        }
    }
    out
}

/// The lines of `text` whose code is `wanted` and that have none of `reasons`
/// on them or on the three lines above, as line numbers. Test modules are
/// skipped.
pub fn unexplained_lines(
    text: &str,
    reasons: &[&str],
    wanted: impl Fn(&str) -> bool,
) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    // Inside a test module: its brace depth so far.
    let mut skipping: Option<i64> = None;
    for (at, line) in lines.iter().enumerate() {
        let code = code_of(line);
        if let Some(depth) = skipping.as_mut() {
            *depth += code.matches('{').count() as i64 - code.matches('}').count() as i64;
            if *depth <= 0 {
                skipping = None;
            }
            continue;
        }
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
            skipping = Some(0);
            continue;
        }
        if !wanted(&code) {
            continue;
        }
        let explained = lines[at.saturating_sub(3)..=at]
            .iter()
            .any(|line| reasons.iter().any(|reason| line.contains(reason)));
        if !explained {
            out.push(at + 1);
        }
    }
    out
}
