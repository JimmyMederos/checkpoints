//! Walk protection, special files, budgets and refusal remedies.

use std::path::Path;

use checkpoint_capture::{capture_files, CaptureRequest, MemorySink};
use checkpoint_format::JsonValue;
use checkpoint_fs::StdRootedDir;

use super::support::{field, reads_through_chmod_zero, TempDir};

/// Boundary checked BEFORE the ignore set: even
/// patterns written to re-include protected paths cannot pull them back in;
/// the store root and floor exclusions apply with NO ignore help at all.
#[test]
fn boundary_precedes_ignore() {
    let base = TempDir::new("boundary");
    let root_path = base.path();
    std::fs::create_dir_all(root_path.join(".git/objects")).unwrap();
    std::fs::write(root_path.join(".git/config"), b"[core]").unwrap();
    std::fs::write(root_path.join(".git/objects/x"), b"git obj").unwrap();
    std::fs::create_dir_all(root_path.join("store/objects")).unwrap();
    std::fs::write(root_path.join("store/objects/blob"), b"store blob").unwrap();
    std::fs::create_dir_all(root_path.join("state")).unwrap();
    std::fs::write(root_path.join("state/floor.json"), b"floor").unwrap();
    std::fs::write(root_path.join("keep.txt"), b"keep").unwrap();
    // A negation ATTEMPT (literal matcher means it matches nothing anyway)
    // plus patterns that would otherwise be the only source of exclusion:
    // the boundaries hold regardless of the ignore set's contents.
    std::fs::write(
        root_path.join(".ckptignore"),
        b"!.git/config\n!store\n!state\n",
    )
    .unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let request = CaptureRequest {
        store_root: Some(root_path.join("store")),
        floor_paths: vec![root_path.join("state/floor.json")],
        ..Default::default()
    };
    let outcome = capture_files(root_path, &root, request, &mut sink, &()).unwrap();

    let entries = field(&outcome.payload, "entries").as_array().unwrap();
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| {
            e.as_object()
                .unwrap()
                .get("path")
                .unwrap()
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(
        paths,
        vec![".ckptignore", "keep.txt"],
        "protected paths never enter the walk"
    );
    // The store's own bytes were never hashed into any blob.
    for bytes in sink.blobs.values() {
        assert_ne!(bytes.as_slice(), b"store blob");
        assert_ne!(bytes.as_slice(), b"git obj");
        assert_ne!(bytes.as_slice(), b"floor");
    }
}

/// A fifo is SKIPPED BY NAME and surfaced as structured notice data
/// (`files/special-files-skipped`, ≤8 rows shown).
#[test]
fn special_files_are_named_in_skipped_and_notices() {
    let base = TempDir::new("special");
    let root_path = base.path();
    std::fs::write(root_path.join("f.txt"), b"x").unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(root_path.join("agent.pipe"))
        .status()
        .expect("mkfifo should be spawnable on linux");
    assert!(status.success(), "mkfifo failed: {status}");

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let outcome =
        capture_files(root_path, &root, CaptureRequest::default(), &mut sink, &()).unwrap();

    let skipped = field(&outcome.payload, "skipped").as_array().unwrap();
    assert_eq!(skipped.len(), 1);
    let row = skipped[0].as_object().unwrap();
    assert_eq!(row.get("path"), Some(&JsonValue::from("agent.pipe")));
    assert_eq!(row.get("kind"), Some(&JsonValue::from("fifo")));

    assert_eq!(outcome.notices.len(), 1);
    let notice = &outcome.notices[0];
    assert_eq!(notice.code, "files/special-files-skipped");
    assert_eq!(notice.level, "loud");
    assert_eq!(notice.total_skipped, 1);
    assert_eq!(notice.rows.len(), 1);
    assert_eq!(notice.rows[0].path, "agent.pipe");
    assert_eq!(notice.rows[0].kind, "fifo");

    // More than 8: rows cap at 8, total carries the real count ("and N more"
    // is the CLI's job to say).
    for index in 0..10 {
        let _ = std::process::Command::new("mkfifo")
            .arg(root_path.join(format!("pipe{index}")))
            .status()
            .unwrap();
    }
    let mut sink2 = MemorySink::default();
    let outcome =
        capture_files(root_path, &root, CaptureRequest::default(), &mut sink2, &()).unwrap();
    let notice = &outcome.notices[0];
    assert_eq!(notice.total_skipped, 11);
    assert_eq!(notice.rows.len(), 8);
}

/// A symlink whose target ESCAPES the root is recorded as data and its
/// target's bytes are NEVER read.
#[test]
fn escaping_symlink_is_recorded_not_followed() {
    std::fs::create_dir_all(std::env::temp_dir()).unwrap();
    let outside =
        std::env::temp_dir().join(format!("ckpt-capture-outside-{}.bin", std::process::id()));
    let _outside_guard = checkpoint_testdir::TestDir::adopt(&outside);
    std::fs::write(&outside, b"OUTSIDE-SENTINEL-BYTES").unwrap();
    let base = TempDir::new("escape-link");
    std::fs::write(base.path().join("inner.txt"), b"inner").unwrap();
    std::os::unix::fs::symlink(&outside, base.path().join("escape")).unwrap();

    let root = StdRootedDir::open(base.path()).unwrap();
    let mut sink = MemorySink::default();
    let outcome = capture_files(
        base.path(),
        &root,
        CaptureRequest::default(),
        &mut sink,
        &(),
    )
    .unwrap();

    let entries = field(&outcome.payload, "entries").as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let link_row = entries
        .iter()
        .find(|e| e.as_object().unwrap().get("kind") == Some(&JsonValue::from("link")))
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(link_row.get("path"), Some(&JsonValue::from("escape")));
    assert_eq!(
        link_row.get("target"),
        Some(&JsonValue::from(outside.to_str().unwrap()))
    );
    // The sentinel bytes never became a blob: only the inner file was read.
    for bytes in sink.blobs.values() {
        assert_ne!(bytes, b"OUTSIDE-SENTINEL-BYTES");
    }
    assert_eq!(sink.blobs.len(), 1);
    let _ = std::fs::remove_file(&outside);
}

#[test]
fn walk_budgets_refuse_depth_and_entries() {
    // Depth budget.
    let base = TempDir::new("budget-depth");
    let mut deep = base.path().to_path_buf();
    for level in 0..8 {
        deep.push(format!("d{level}"));
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("leaf.txt"), b"x").unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    let mut sink = MemorySink::default();
    let request = CaptureRequest {
        budgets: checkpoint_capture::WalkBudgets {
            max_depth: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    let err = capture_files(base.path(), &root, request, &mut sink, &()).unwrap_err();
    assert_eq!(err.code, "files/walk-budget-exceeded", "{err}");
    assert_eq!(err.detail.get("resource"), Some(&JsonValue::from("depth")));

    // Entry budget.
    let base = TempDir::new("budget-entries");
    for index in 0..10 {
        std::fs::write(base.path().join(format!("f{index}.txt")), b"x").unwrap();
    }
    let root = StdRootedDir::open(base.path()).unwrap();
    let mut sink = MemorySink::default();
    let request = CaptureRequest {
        budgets: checkpoint_capture::WalkBudgets {
            max_entries: 5,
            ..Default::default()
        },
        ..Default::default()
    };
    let err = capture_files(base.path(), &root, request, &mut sink, &()).unwrap_err();
    assert_eq!(err.code, "files/walk-budget-exceeded", "{err}");
    assert_eq!(
        err.detail.get("resource"),
        Some(&JsonValue::from("entries"))
    );
    assert!(sink.blobs.is_empty());
}

/// An unreadable directory refuses the WHOLE capture with the remedy named.
#[test]
fn unreadable_directory_refuses_the_capture() {
    let base = TempDir::new("unreadable-dir");
    std::fs::create_dir_all(base.path().join("locked/deep")).unwrap();
    std::fs::write(base.path().join("locked/deep/f.txt"), b"x").unwrap();
    std::fs::write(base.path().join("top.txt"), b"y").unwrap();
    if reads_through_chmod_zero(&base.path().join("locked")) {
        return; // privileged environment: the fixture cannot be hostile here
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        base.path().join("locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();

    let root = StdRootedDir::open(base.path()).unwrap();
    let mut sink = MemorySink::default();
    let err = capture_files(
        base.path(),
        &root,
        CaptureRequest::default(),
        &mut sink,
        &(),
    )
    .unwrap_err();
    assert_eq!(err.code, "files/unreadable-directory", "{err}");
    assert_eq!(
        err.detail.get("remedy"),
        Some(&JsonValue::from(".ckptignore"))
    );
    assert_eq!(err.detail.get("code"), Some(&JsonValue::from("EACCES")));
    assert!(sink.blobs.is_empty(), "no partial capture may survive");
}

/// Capture the tree at `base` with `.ckptignore` holding `ignore_body`.
fn capture_with_ignore(
    base: &Path,
    ignore_body: &str,
) -> Result<JsonValue, checkpoint_format::CheckpointError> {
    std::fs::write(base.join(".ckptignore"), ignore_body).unwrap();
    let root = StdRootedDir::open(base).unwrap();
    let mut sink = MemorySink::default();
    capture_files(base, &root, CaptureRequest::default(), &mut sink, &())
        .map(|outcome| outcome.payload)
}

fn captured_paths(payload: &JsonValue) -> Vec<String> {
    field(payload, "entries")
        .as_array()
        .unwrap()
        .iter()
        .map(|e| field(e, "path").as_str().unwrap().to_string())
        .collect()
}

/// The ignore rules apply BEFORE the portability check on names. A colon
/// (an ISO timestamp in a log name), a trailing dot or a trailing space is
/// legal on Linux but refused as unportable; when `.ckptignore` excludes
/// such a path the capture must skip it, or the refusal's own remedy
/// ("exclude that path in .ckptignore") could never work.
#[test]
fn an_ignored_unportable_name_is_skipped_not_refused() {
    let base = TempDir::new("ignored-unportable");
    std::fs::write(base.path().join("run-2026-11-02T10:00.log"), b"x").unwrap();
    std::fs::create_dir(base.path().join("cache.")).unwrap();
    std::fs::write(base.path().join("cache./a"), b"a").unwrap();
    std::fs::write(base.path().join("keep.txt"), b"k").unwrap();

    let payload = capture_with_ignore(base.path(), "*.log\ncache./\n").unwrap();
    assert_eq!(captured_paths(&payload), [".ckptignore", "keep.txt"]);
}

/// A name that is NOT ignored still refuses, naming the exact path and a
/// `.ckptignore` line that excludes exactly it; adding that line lets the
/// capture through.
#[test]
fn an_unportable_name_refuses_naming_the_path_and_a_line_that_excludes_it() {
    for (dir, name) in [
        ("logs", "run-2026-11-02T10:00.log"),
        ("logs", "notes."),
        ("logs", "draft "),
        ("", "a\\b"),
    ] {
        let base = TempDir::new("unportable");
        let rel = if dir.is_empty() {
            name.to_string()
        } else {
            std::fs::create_dir(base.path().join(dir)).unwrap();
            format!("{dir}/{name}")
        };
        std::fs::write(base.path().join(&rel), b"x").unwrap();
        std::fs::write(base.path().join("keep.txt"), b"k").unwrap();

        let err = capture_with_ignore(base.path(), "").unwrap_err();
        assert_eq!(err.code, "files/unreadable-directory", "{err}");
        assert_eq!(err.detail.get("path"), Some(&JsonValue::from(rel.as_str())));
        assert_eq!(
            err.detail.get("code"),
            Some(&JsonValue::from("invalid-name"))
        );
        let line = err
            .detail
            .get("pattern")
            .and_then(JsonValue::as_str)
            .unwrap_or_else(|| panic!("no suggested pattern: {err:?}"))
            .to_string();
        assert!(err.message.contains(&line), "{err}");

        let payload = capture_with_ignore(base.path(), &format!("{line}\n"))
            .unwrap_or_else(|e| panic!("the suggested line {line:?} did not exclude {rel:?}: {e}"));
        assert_eq!(captured_paths(&payload), [".ckptignore", "keep.txt"]);
    }
}

/// A non-UTF-8 name: the refusal names the entry itself, its invalid bytes
/// escaped as `\xNN`, not just its parent directory. The ignore rules match
/// that escaped spelling, so both a wildcard and the suggested exact line
/// exclude it.
#[test]
fn a_non_utf8_name_is_named_escaped_and_can_be_ignored() {
    use std::os::unix::ffi::OsStrExt;
    let base = TempDir::new("non-utf8");
    std::fs::create_dir(base.path().join("logs")).unwrap();
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.log");
    let written = std::fs::write(base.path().join("logs").join(name), b"x");
    if cfg!(target_os = "macos") {
        // APFS stores names as UTF-8 and refuses any other (EILSEQ), so no
        // such entry can ever be in a tree there: assert exactly that.
        let err = written.expect_err("APFS took a non-UTF-8 name");
        const DARWIN_EILSEQ: i32 = 92;
        assert_eq!(err.raw_os_error(), Some(DARWIN_EILSEQ), "{err}");
        return;
    }
    written.expect("the temporary directory refused a non-UTF-8 name");
    std::fs::write(base.path().join("keep.txt"), b"k").unwrap();

    let err = capture_with_ignore(base.path(), "").unwrap_err();
    assert_eq!(err.code, "files/unreadable-directory", "{err}");
    assert_eq!(
        err.detail.get("path"),
        Some(&JsonValue::from("logs/caf\\xe9.log"))
    );
    assert_eq!(
        err.detail.get("code"),
        Some(&JsonValue::from("invalid-name"))
    );
    assert!(err.message.contains("logs/caf\\xe9.log"), "{err}");
    let line = err
        .detail
        .get("pattern")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    assert_eq!(line, "/logs/caf\\xe9.log");

    for body in ["*.log\n".to_string(), format!("{line}\n")] {
        let payload = capture_with_ignore(base.path(), &body).unwrap();
        assert_eq!(
            captured_paths(&payload),
            [".ckptignore", "keep.txt"],
            "{body}"
        );
    }
}

/// An unreadable FILE refuses typed too (`files/unreadable-file`).
#[test]
fn unreadable_file_refuses_typed() {
    let base = TempDir::new("unreadable-file");
    std::fs::write(base.path().join("secret.txt"), b"s").unwrap();
    if reads_through_chmod_zero(base.path()) {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        base.path().join("secret.txt"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();

    let root = StdRootedDir::open(base.path()).unwrap();
    let mut sink = MemorySink::default();
    let err = capture_files(
        base.path(),
        &root,
        CaptureRequest::default(),
        &mut sink,
        &(),
    )
    .unwrap_err();
    assert_eq!(err.code, "files/unreadable-file", "{err}");
    assert_eq!(err.detail.get("path"), Some(&JsonValue::from("secret.txt")));
    assert_eq!(
        err.detail.get("remedy"),
        Some(&JsonValue::from(".ckptignore"))
    );
}
