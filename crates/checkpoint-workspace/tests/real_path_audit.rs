//! Every raw `canonicalize` in the workspace and CLI sources either goes
//! through `checkpoint_fs::ntfs::real_path` (plain on Windows, compared with
//! `same_path` / `path_within`) or says why not in a `real-path:` comment on
//! the line or just above it (docs/HAZARDS.md W31). On Windows the raw call
//! answers `\\?\C:\...`, in the case and long names found on disk; comparing
//! that with a recorded or typed path byte for byte missed a store inside a
//! tree, and refused every git tree as a subdirectory of itself.
//!
//! So does every `==`, `!=` or `starts_with` on a recorded path: a field
//! named `path` or `target` (a registry record's tree, a restore's target).
//! Byte for byte, `C:\work\foo` is not `C:\work\Foo`, and `ws new` once made
//! a second workspace on a tree the registry already held.
//!
//! The scan reads lines, not Rust: it is a tripwire for the usual spellings,
//! not a proof. Test modules are skipped (an inline `mod … {` under a `cfg`
//! naming `test`, to its closing brace), and so are files named `tests.rs` or
//! `*_tests.rs` or under a `tests` directory.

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

/// A call of `canonicalize` itself, however imported: `fs::canonicalize(`,
/// a bare `canonicalize(` or `.canonicalize()`, but not
/// `canonicalize_plain(` or another name ending in it.
fn raw_call(code: &str) -> bool {
    code.match_indices("canonicalize(").any(|(at, _)| {
        !code[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// Whether an operand names a recorded path: `r.path`, `&op.target`, and
/// the end of `Path::new(&r.path)` as the operand before an operator.
fn recorded(operand: &str) -> bool {
    let operand = operand
        .trim()
        .trim_start_matches(['&', '*'])
        .trim_end_matches([')', ']']);
    operand.ends_with(".path") || operand.ends_with(".target")
}

/// The operand ending where `code` ends, and the one starting where it
/// starts.
fn last_operand(code: &str) -> &str {
    let code = code.trim_end();
    code.rsplit([' ', '(', '!', '|', '{', ',', '='])
        .next()
        .unwrap_or("")
}

fn first_operand(code: &str) -> &str {
    let code = code.trim_start();
    code.split([' ', ')', '}', ';', ',', '|'])
        .next()
        .unwrap_or("")
}

/// A recorded path compared byte for byte.
fn raw_compare(code: &str) -> bool {
    let equality = code
        .match_indices("==")
        .chain(code.match_indices("!="))
        .any(|(at, _)| {
            let (left, right) = (last_operand(&code[..at]), first_operand(&code[at + 2..]));
            // `r.path != PathState::Ok`, `ev.target == Target::Absent`: a value.
            let value = |o: &str| o.contains("::") && !o.contains('(');
            (recorded(left) || recorded(right)) && !value(left) && !value(right)
        });
    let prefix = code.match_indices(".starts_with(").any(|(at, op)| {
        recorded(last_operand(&code[..at])) || recorded(first_operand(&code[at + op.len()..]))
    });
    equality || prefix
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

/// The unexplained raw calls in `text`, as line numbers.
fn unexplained(text: &str) -> Vec<usize> {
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
        if !raw_call(&code) && !raw_compare(&code) {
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
        "raw canonicalize, or a recorded path compared byte for byte, without \
         `checkpoint_fs::ntfs::{{real_path, same_path, path_within}}` or a `real-path:` \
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
    // An inline test module ends at its closing brace, not at the file's end.
    assert_eq!(
        unexplained(
            "#[cfg(test)]\nmod tests {\n    fn f() {\n        fs::canonicalize(p);\n    }\n}\n\
             fs::canonicalize(q);\n"
        ),
        vec![7]
    );
    // Braces in a string do not end it early.
    assert_eq!(
        unexplained("#[cfg(test)]\nmod tests {\n    let s = \"}\";\n    canonicalize(p);\n}\n"),
        Vec::<usize>::new()
    );
    // Imported bare, the call is still seen; a longer name is not it.
    assert_eq!(
        unexplained("use std::fs::canonicalize;\nlet a = canonicalize(p)?;\n"),
        vec![2]
    );
    assert!(unexplained("let a = my_canonicalize(p);\n").is_empty());
}

#[test]
fn the_audit_sees_a_recorded_path_compared_byte_for_byte() {
    for raw in [
        "if r.path == record.path {",
        "    && (r.path == tree_text",
        ".find(|r| r.path == tree_text && r.state == STATE_READY)",
        "if other.path != target {",
        "op.in_progress() && op.target == record.path",
        "Path::new(&record.path).starts_with(&r.path)",
        "tree.starts_with(&r.path)",
        // As `default_target` once spelled them.
        "                && (Path::new(&r.path) == path",
        ".is_some_and(|op| op.in_progress() && Path::new(&op.target) == path))",
        "if path == Path::new(&r.path) {",
    ] {
        assert_eq!(unexplained(raw), vec![1], "{raw}");
    }
    for fine in [
        "if same_place(&r.path, &record.path) {",
        "path_within(Path::new(tree_text), Path::new(&r.path))",
        "live.path != PathState::Ok",
        "if ev.target == Target::Absent {",
        "r.state == STATE_READY",
        "let s = \"a.path == b.path\";",
        "// r.path == record.path",
        "// real-path: repo-relative rows\nif row.path == entry.path {",
    ] {
        assert!(unexplained(fine).is_empty(), "{fine}");
    }
}
