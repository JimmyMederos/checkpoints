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

/// `lines` without what the parentheses of every `call` (which ends in its
/// opening one) hold, on however many lines.
fn without_arguments_of(lines: &mut [String], call: &str) {
    let mut depth = 0usize;
    for line in lines {
        let mut out = String::new();
        let mut rest = line.as_str();
        while !rest.is_empty() {
            if depth == 0 {
                let Some(at) = rest.find(call) else { break };
                let (before, after) = rest.split_at(at + call.len());
                out.push_str(before);
                rest = after;
                depth = 1;
                continue;
            }
            let c = rest.chars().next().unwrap();
            rest = &rest[c.len_utf8()..];
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
        }
        out.push_str(rest);
        *line = out;
    }
    assert_eq!(depth, 0, "the arguments of `{call}` do not end");
}

/// The lines of `text` whose code is `wanted` and that have none of `reasons`
/// on them or on the three lines above, as line numbers. A reason is for the
/// next such call only, and what is inside the parentheses of `excused` needs
/// none. Test modules are skipped.
pub fn unexplained_lines(
    text: &str,
    reasons: &[&str],
    excused: Option<&str>,
    wanted: impl Fn(&str) -> bool,
) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let mut asked: Vec<String> = lines.iter().map(|line| code_of(line)).collect();
    if let Some(call) = excused {
        without_arguments_of(&mut asked, call);
    }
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
        if !wanted(&asked[at]) {
            continue;
        }
        let first = (at.saturating_sub(3)..at)
            .rev()
            .find(|above| wanted(&code_of(lines[*above])))
            .map_or(at.saturating_sub(3), |above| above + 1);
        let explained = lines[first..=at]
            .iter()
            .any(|line| reasons.iter().any(|reason| line.contains(reason)));
        if !explained {
            out.push(at + 1);
        }
    }
    out
}
