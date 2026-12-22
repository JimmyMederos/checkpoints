//! Keeps docs/CLI.md honest about refusal codes, so the document cannot drift
//! from the code:
//!
//! - every refusal code the page names (a backticked `area/name`) exists as a
//!   string literal in some crate's source;
//! - the exit-code lists in the page (the `exit-codes` marker blocks) say what
//!   `checkpoint_cli::refusal::exit_code_for` says, in both directions: every
//!   documented code maps to the documented exit, and every code in the source
//!   that maps to an exit other than 1 is documented.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use checkpoint_cli::refusal::exit_code_for;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// All text of every crate's `src/` tree.
fn all_source() -> String {
    let mut files = Vec::new();
    let crates = workspace_root().join("crates");
    for entry in std::fs::read_dir(crates).expect("crates dir").flatten() {
        rust_sources(&entry.path().join("src"), &mut files);
    }
    files.sort();
    files
        .iter()
        .map(|file| std::fs::read_to_string(file).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_code(token: &str) -> bool {
    let Some((area, name)) = token.split_once('/') else {
        return false;
    };
    !area.is_empty()
        && !name.is_empty()
        && area.chars().all(|c| c.is_ascii_lowercase() || c == '-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn backticked(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut parts = text.split('`');
    parts.next();
    while let Some(token) = parts.next() {
        out.push(token.to_string());
        parts.next();
    }
    out
}

fn cli_doc() -> String {
    std::fs::read_to_string(workspace_root().join("docs/CLI.md")).expect("docs/CLI.md")
}

#[test]
fn every_refusal_code_named_in_the_cli_page_exists_in_the_source() {
    let source = all_source();
    let mut missing = Vec::new();
    for token in backticked(&cli_doc()) {
        // A code is a string of its own, or opens a message (`"code: ..."`).
        let defined =
            source.contains(&format!("\"{token}\"")) || source.contains(&format!("\"{token}: "));
        if is_code(&token) && !defined {
            missing.push(token);
        }
    }
    missing.sort();
    missing.dedup();
    assert!(
        missing.is_empty(),
        "docs/CLI.md names refusal codes that no source file defines: {missing:?}"
    );
}

/// The codes in each `<!-- exit-codes: N --> ... <!-- /exit-codes -->` block.
fn documented_exits(doc: &str) -> Vec<(i32, BTreeSet<String>)> {
    let mut blocks = Vec::new();
    let mut rest = doc;
    while let Some(start) = rest.find("<!-- exit-codes:") {
        let after = &rest[start + "<!-- exit-codes:".len()..];
        let close = after.find("-->").expect("marker close");
        let exit: i32 = after[..close].trim().parse().expect("exit number");
        let body_start = &after[close + 3..];
        let end = body_start.find("<!-- /exit-codes -->").expect("block end");
        let codes: BTreeSet<String> = backticked(&body_start[..end])
            .into_iter()
            .filter(|token| is_code(token))
            .collect();
        blocks.push((exit, codes));
        rest = &body_start[end..];
    }
    blocks
}

#[test]
fn the_documented_exit_codes_are_exactly_what_exit_code_for_says() {
    let doc = cli_doc();
    let blocks = documented_exits(&doc);
    assert!(
        blocks.len() >= 3,
        "docs/CLI.md lost its exit-code blocks: {blocks:?}"
    );
    // Documented -> the function.
    for (exit, codes) in &blocks {
        for code in codes {
            assert_eq!(
                exit_code_for(code),
                *exit,
                "docs/CLI.md lists {code} under exit {exit}"
            );
        }
    }
    // The function -> documented: every code literal in the source that does
    // not exit 1 must be listed under its exit.
    let source = all_source();
    let mut candidates = BTreeSet::new();
    for piece in source.split('"').skip(1).step_by(2) {
        if is_code(piece) {
            candidates.insert(piece.to_string());
        }
    }
    for code in candidates {
        let exit = exit_code_for(&code);
        if exit != 1 {
            let listed = blocks
                .iter()
                .any(|(listed_exit, codes)| *listed_exit == exit && codes.contains(&code));
            assert!(
                listed,
                "{code} exits {exit} but docs/CLI.md does not say so"
            );
        }
    }
}
