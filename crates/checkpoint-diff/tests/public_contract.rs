//! Executable snapshot for the Wave 1 public surface and refusal vocabulary.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn frozen_public_surface_still_compiles_at_its_published_paths() {
    use checkpoint_diff as api;

    let _ = api::classify_content;
    let _ = api::diff_file_content;
    let _ = api::diff_lines;
    let _ = api::split_lines;
    let _ = api::diff_tree;
    let _ = api::diff_checkpoints;
    let _ = api::diff_since_fork;
    let _ = api::diff_command;
    let _: Option<api::DiffCommandRequest> = None;
    let _ = api::DiffCommandForm::Checkpoint { to: String::new() };
    let _ = api::DiffCommandForm::SinceFork { to: None };
    let _ = api::DiffCommandForm::Tree {
        root: PathBuf::new(),
    };
    let _ = api::Detail::Files;
    let _ = api::DiffOptions::default();

    let _ = (
        api::BINARY_SNIFF_BYTES,
        api::DEFAULT_CONTEXT_LINES,
        api::MAX_DIFF_FILE_BYTES,
        api::MAX_DIFF_LINES,
        api::MAX_EDIT_DISTANCE,
        api::MAX_ROWS_PER_FILE,
        api::DEFAULT_DIFF_BUDGET_BYTES,
        api::DIFF_DETAIL_FILES,
        api::DIFF_DETAIL_HUNKS,
        api::DIFF_FORM_TREE,
        api::DIFF_FORM_CHECKPOINT,
        api::DIFF_FORM_FORK,
        api::DIFF_SCHEMA_VERSION,
        api::MAX_FILE_ROWS,
        api::STATUS_ADDED,
        api::STATUS_CHANGED,
        api::STATUS_MODE_ONLY,
        api::STATUS_REMOVED,
        api::HUNKS_CONTENT_GONE,
        api::HUNKS_DROPPED_BY_BUDGET,
        api::HUNKS_NOT_REQUESTED,
        api::HUNKS_NO_CONTENT_CHANGE,
        api::HUNKS_UNREADABLE,
    );

    let _ = api::budget::exact_bytes(|_| checkpoint_format::value::JsonValue::Null)
        .expect("public exact_bytes remains callable");
    let _ = api::budget::seal_budget;
    let _ = api::text_diff::diff_lines_bounded;
    let _ = api::text_diff::build_hunks;
    let _: Option<api::text_diff::Classified> = None;
    let _: Option<api::text_diff::Run> = None;
    let _: Option<api::text_diff::LineScript> = None;
    let _: Option<api::text_diff::BuiltHunks> = None;
    let _: Option<api::text_diff::FileDiff> = None;
}

#[test]
fn command_request_public_fields_and_types_are_frozen() {
    use checkpoint_diff::{Detail, DiffCommandForm, DiffCommandRequest};
    use checkpoint_format::ApiNumber;

    let request = DiffCommandRequest {
        from: Some("main".to_string()),
        form: DiffCommandForm::Tree {
            root: PathBuf::from("work"),
        },
        paths: vec!["src".to_string()],
        detail: Detail::Hunks,
        budget_bytes: ApiNumber::finite(1.5).unwrap(),
        context: ApiNumber::finite(3.0).unwrap(),
    };
    let _: Option<String> = request.from;
    let _: DiffCommandForm = request.form;
    let _: Vec<String> = request.paths;
    let _: Detail = request.detail;
    let _: ApiNumber = request.budget_bytes;
    let _: ApiNumber = request.context;
}

#[test]
// The explicit complex pointer is the API-shape assertion; hiding it behind
// an alias would weaken the contract this test exists to enforce.
#[allow(clippy::type_complexity)]
fn frozen_text_diff_signatures_and_data_shapes_compile() {
    use checkpoint_diff::text_diff as api;
    use checkpoint_format::JsonValue;

    let _: fn(&[u8]) -> api::Classified = api::classify_content;
    let _: fn(&str) -> (Vec<String>, bool) = api::split_lines;
    let _: fn(&[String], &[String]) -> api::LineScript = api::diff_lines;
    let _: fn(&[String], &[String], usize, usize) -> api::LineScript = api::diff_lines_bounded;
    let _: fn(&[String], &[String], &[api::Run], usize, usize) -> api::BuiltHunks =
        api::build_hunks;
    let _: fn(&[u8], &[u8], usize, usize) -> api::FileDiff = api::diff_file_content;

    let api::Classified {
        content,
        reason,
        text,
    } = api::classify_content(b"");
    let _ = (content, reason, text);
    let api::Run { t, a, b, count } = api::Run {
        t: "ctx",
        a: None,
        b: None,
        count: 0,
    };
    let _ = (t, a, b, count);
    let api::LineScript {
        runs,
        complete,
        reason,
        distance,
        changed_lines,
    } = api::diff_lines(&[], &[]);
    let _ = (runs, complete, reason, distance, changed_lines);
    let api::BuiltHunks {
        hunks,
        state,
        more_changes,
        rows,
    } = api::build_hunks(&[], &[], &[], 0, 0);
    let _ = (hunks, state, more_changes, rows);
    let api::FileDiff {
        hunks,
        state,
        more_changes,
        detail,
        content,
        final_newline,
    } = api::diff_file_content(&[], &[], 0, 0);
    let _: Vec<JsonValue> = hunks;
    let _ = (state, more_changes, detail, content, final_newline);
}

#[test]
fn text_diff_cleanup_modules_are_exactly_private() {
    let source = fs::read_to_string(source_root().join("text_diff.rs")).expect("read facade");
    for module in ["classification", "config", "file", "hunks", "script"] {
        assert!(source
            .lines()
            .any(|line| line.trim() == format!("mod {module};")));
        assert!(!source
            .lines()
            .any(|line| line.trim() == format!("pub mod {module};")));
    }
}

#[test]
fn private_cleanup_modules_do_not_become_public_facades() {
    let lib = fs::read_to_string(source_root().join("lib.rs")).expect("read lib.rs");
    for module in [
        "compare",
        "config",
        "content",
        "model",
        "response",
        "selection",
    ] {
        assert!(lib
            .lines()
            .any(|line| line.trim() == format!("mod {module};")));
        assert!(!lib
            .lines()
            .any(|line| line.trim() == format!("pub mod {module};")));
    }
}

#[test]
fn diff_refusal_snapshot_is_exact() {
    let mut files = Vec::new();
    rust_files(&source_root(), &mut files);
    let mut found = BTreeSet::new();
    for file in files {
        let source = fs::read_to_string(&file).expect("read Rust source");
        for quoted in source.split('"').skip(1).step_by(2) {
            if quoted.starts_with("diff/")
                && quoted[5..]
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
            {
                found.insert(quoted.to_string());
            }
        }
    }
    let expected = BTreeSet::from([
        "diff/bad-budget".to_string(),
        "diff/bad-context".to_string(),
        "diff/bad-detail".to_string(),
        "diff/fork-point-gone".to_string(),
        "diff/fork-point-has-no-files".to_string(),
        "diff/fork-point-unreadable".to_string(),
        "diff/no-files-lane".to_string(),
        "diff/no-fork-point".to_string(),
    ]);
    assert_eq!(found, expected);
}

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}
