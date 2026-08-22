//! Gate 2 CAPTURE-lane integration tests. Disposable temp roots only; the
//! hostile cases (boundaries, links escaping the root, fifos, unreadable
//! paths, racing writers) all live inside `std::env::temp_dir` and are
//! removed on drop.

#![cfg(target_os = "linux")]

use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::{
    capture_files, normalize_scope_selectors, CaptureRequest, MemorySink, RaceProbe,
    MAX_CAPTURE_FILE_BYTES,
};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::StdRootedDir;

// ------------------------------------------------------------------ helpers

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-capture-test-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Best effort restore so an unreadable fixture can still be removed.
        let _ = chmod_recursive(&self.0, 0o755, 0o644);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn chmod_recursive(path: &Path, dir_mode: u32, file_mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(dir_mode))?;
        for entry in std::fs::read_dir(path)? {
            chmod_recursive(&entry?.path(), dir_mode, file_mode)?;
        }
    } else if meta.is_file() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(file_mode))?;
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn field<'a>(payload: &'a JsonValue, key: &str) -> &'a JsonValue {
    payload.as_object().unwrap().get(key).unwrap()
}

/// True when the process can read things it chmod'd 000 (i.e. running with
/// privileges that make the EACCES fixtures meaningless).
fn reads_through_chmod_zero(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000));
    let readable = std::fs::read_dir(path).is_ok();
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    readable
}

// ------------------------------------------------------------------- tests

#[test]
fn the_cap_constant_is_the_shipped_law() {
    assert_eq!(MAX_CAPTURE_FILE_BYTES, 256 * 1024 * 1024);
    assert_eq!(MAX_CAPTURE_FILE_BYTES, 268_435_456);
}

/// Golden payload shape vs a hand-built expected JsonValue: envelope key
/// order, link rows, mode present on linux, ignored file absent entirely,
/// scope omitted for whole-root, empty skipped array.
#[test]
fn golden_whole_root_payload() {
    let base = TempDir::new("golden");
    let root_path = base.path();
    std::fs::create_dir(root_path.join("src")).unwrap();
    std::fs::write(root_path.join("src/lib.rs"), b"lib bytes").unwrap();
    std::fs::write(root_path.join("run.sh"), b"#!/bin/sh\n").unwrap();
    std::fs::write(root_path.join("notes.md"), b"ignored").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        root_path.join("src/lib.rs"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    std::fs::set_permissions(
        root_path.join("run.sh"),
        std::fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    std::os::unix::fs::symlink("src/lib.rs", root_path.join("link")).unwrap();
    std::fs::write(
        root_path.join(".secodeignore"),
        b"# comments dropped\nnotes.md\n",
    )
    .unwrap();
    std::fs::set_permissions(
        root_path.join(".secodeignore"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let request = CaptureRequest {
        root_id: Some("golden-root-id".to_string()),
        captured_at: Some("2026-08-22T00:00:00.000Z".to_string()),
        ..Default::default()
    };
    let outcome = capture_files(root_path, &root, request, &mut sink, &()).unwrap();

    let mut expected = JsonObject::new();
    expected.set("root_id", JsonValue::from("golden-root-id"));
    expected.set("captured_at", JsonValue::from("2026-08-22T00:00:00.000Z"));
    let mut ignore = JsonObject::new();
    ignore.set("source", JsonValue::from(".secodeignore"));
    ignore.set(
        "patterns",
        JsonValue::Array(vec![JsonValue::from("notes.md")]),
    );
    expected.set("ignore", JsonValue::Object(ignore));
    // NO scope field at all — omitted entirely when whole-root.
    // UTF-16 sort: ".secodeignore" < "link" < "run.sh" < "src/lib.rs".
    expected.set(
        "entries",
        JsonValue::Array(vec![
            JsonValue::Object({
                let mut row = JsonObject::new();
                row.set("path", JsonValue::from(".secodeignore"));
                row.set("kind", JsonValue::from("file"));
                row.set("size", JsonValue::from(28i64));
                row.set(
                    "hash",
                    JsonValue::from(sha256_hex(b"# comments dropped\nnotes.md\n")),
                );
                row.set("mode", JsonValue::from(0o600i64));
                row
            }),
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from("link")),
                ("kind", JsonValue::from("link")),
                ("target", JsonValue::from("src/lib.rs")),
            ])),
            JsonValue::Object({
                let mut row = JsonObject::new();
                row.set("path", JsonValue::from("run.sh"));
                row.set("kind", JsonValue::from("file"));
                row.set("size", JsonValue::from(10i64));
                row.set("hash", JsonValue::from(sha256_hex(b"#!/bin/sh\n")));
                row.set("mode", JsonValue::from(0o750i64));
                row
            }),
            JsonValue::Object({
                let mut row = JsonObject::new();
                row.set("path", JsonValue::from("src/lib.rs"));
                row.set("kind", JsonValue::from("file"));
                row.set("size", JsonValue::from(9i64));
                row.set("hash", JsonValue::from(sha256_hex(b"lib bytes")));
                row.set("mode", JsonValue::from(0o640i64));
                row
            }),
        ]),
    );
    expected.set("skipped", JsonValue::Array(vec![]));

    assert_eq!(
        outcome.payload,
        JsonValue::Object(expected),
        "{:#?}",
        outcome.payload
    );
    assert!(outcome.notices.is_empty());
    // The sink received every file's content exactly (ignore file included —
    // the capture does not silently exempt it).
    assert_eq!(sink.blobs.len(), 3);
    assert_eq!(
        sink.blobs.get(&sha256_hex(b"lib bytes")).map(Vec::as_slice),
        Some(b"lib bytes".as_slice())
    );
}

/// Boundary checked BEFORE the ignore set (`files-lane.mjs:210-218`): even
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
        root_path.join(".secodeignore"),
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
        vec![".secodeignore", "keep.txt"],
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
    let outside =
        std::env::temp_dir().join(format!("ckpt-capture-outside-{}.bin", std::process::id()));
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

/// The per-file ceiling refuses by name via an INJECTED smaller limit (the
/// JS injectable `maxFileBytes` shape), and a file exactly at the limit is
/// admitted.
#[test]
fn injected_cap_refuses_by_name_and_admits_boundary_size() {
    let base = TempDir::new("cap");
    let root_path = base.path();
    std::fs::write(root_path.join("big.bin"), vec![0u8; 1000]).unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let request = CaptureRequest {
        max_file_bytes: 999,
        ..Default::default()
    };
    let err = capture_files(root_path, &root, request, &mut sink, &()).unwrap_err();
    assert_eq!(err.code, "files/file-too-large", "{err}");
    assert_eq!(err.detail.get("path"), Some(&JsonValue::from("big.bin")));
    assert_eq!(err.detail.get("size"), Some(&JsonValue::Int(1000)));
    assert_eq!(err.detail.get("limit"), Some(&JsonValue::Int(999)));
    assert_eq!(
        err.detail.get("remedy"),
        Some(&JsonValue::from(".secodeignore"))
    );
    // Nothing was published before the refusal.
    assert!(sink.blobs.is_empty());

    // At the limit: admitted (strictly-greater refusal).
    let mut sink = MemorySink::default();
    let request = CaptureRequest {
        max_file_bytes: 1000,
        ..Default::default()
    };
    let outcome = capture_files(root_path, &root, request, &mut sink, &()).unwrap();
    assert_eq!(
        field(&outcome.payload, "entries").as_array().unwrap().len(),
        1
    );
}

/// Test seam for the stability protocol: appends one byte to the watched
/// file after hashing, `mutations_left` times — a deterministic stand-in for
/// a racing writer acting between observations.
struct MutatingProbe {
    root: PathBuf,
    rel: &'static str,
    mutations_left: Cell<u32>,
}

impl MutatingProbe {
    fn appending(root: &Path, rel: &'static str, times: u32) -> Self {
        MutatingProbe {
            root: root.to_path_buf(),
            rel,
            mutations_left: Cell::new(times),
        }
    }
}

impl RaceProbe for MutatingProbe {
    fn on_hashed(&self, rel: &str) {
        if rel == self.rel && self.mutations_left.get() > 0 {
            self.mutations_left.set(self.mutations_left.get() - 1);
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(self.root.join(rel))
                .unwrap();
            f.write_all(b"x").unwrap();
        }
    }
}

/// One mid-read mutation → the round is discarded and RETRIED; the published
/// size/hash describe the SECOND (stable) observation, i.e. the length
/// actually hashed.
#[test]
fn stability_protocol_retries_a_single_race_then_succeeds() {
    let base = TempDir::new("retry");
    let root_path = base.path();
    std::fs::write(root_path.join("watched.txt"), b"hello").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let probe = MutatingProbe::appending(root_path, "watched.txt", 1);
    let captured = checkpoint_capture::read_for_capture(
        &root,
        "watched.txt",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap();

    // The mutation landed after the FIRST hash; the recorded facts come from
    // the second round: size = length actually hashed (6), not walk-time 5.
    assert_eq!(captured.size, 6, "{captured:?}");
    assert_eq!(captured.hash, sha256_hex(b"hellox"));
    assert_eq!(
        sink.blobs.get(&captured.hash).map(Vec::as_slice),
        Some(b"hellox".as_slice())
    );
}

/// A writer that races EVERY round drives the bounded retry to refusal:
/// `files/changed-during-capture`, naming the path, publishing NOTHING.
#[test]
fn stability_protocol_refuses_after_bounded_retries() {
    let base = TempDir::new("unstable");
    let root_path = base.path();
    std::fs::write(root_path.join("hot.txt"), b"hot").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let probe = MutatingProbe::appending(root_path, "hot.txt", u32::MAX);
    let err = checkpoint_capture::read_for_capture(
        &root,
        "hot.txt",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap_err();
    assert_eq!(err.code, "files/changed-during-capture", "{err}");
    assert_eq!(err.detail.get("path"), Some(&JsonValue::from("hot.txt")));
    // Never publish inconsistent metadata: zero blobs left the protocol.
    assert!(sink.blobs.is_empty(), "{:?}", sink.blobs.keys());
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

/// UTF-16 code-unit order, pinned: 'Z'(90) < 'a'(97) < 'ä'(228) < '文'
/// (0x6587) — NOT locale collation.
#[test]
fn utf16_code_unit_sort_order_with_non_ascii_names() {
    let base = TempDir::new("utf16-sort");
    for name in ["zeta.txt", "Zeta.txt", "alpha.txt", "äpple.txt", "文.txt"] {
        std::fs::write(base.path().join(name), b"x").unwrap();
    }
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
    let paths: Vec<String> = entries
        .iter()
        .map(|e| {
            e.as_object()
                .unwrap()
                .get("path")
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        paths,
        vec!["Zeta.txt", "alpha.txt", "zeta.txt", "äpple.txt", "文.txt"]
    );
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
        Some(&JsonValue::from(".secodeignore"))
    );
    assert_eq!(err.detail.get("code"), Some(&JsonValue::from("EACCES")));
    assert!(sink.blobs.is_empty(), "no partial capture may survive");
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
        Some(&JsonValue::from(".secodeignore"))
    );
}

/// Scope behavior: whole-root omits the field ENTIRELY; a scope narrows what
/// gets read while keeping the boundary/budget enforcement of the full walk.
#[test]
fn scope_is_omitted_when_whole_root_and_present_when_scoped() {
    let base = TempDir::new("scope");
    std::fs::create_dir(base.path().join("src")).unwrap();
    std::fs::write(base.path().join("src/a.rs"), b"a").unwrap();
    std::fs::write(base.path().join("b.md"), b"b").unwrap();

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
    assert!(
        !outcome.payload.as_object().unwrap().contains_key("scope"),
        "whole-root payload must omit scope entirely"
    );

    let mut sink = MemorySink::default();
    let request = CaptureRequest {
        scope_selectors: Some(vec!["src".to_string()]),
        ..Default::default()
    };
    let outcome = capture_files(base.path(), &root, request, &mut sink, &()).unwrap();
    let scope = field(&outcome.payload, "scope").as_object().unwrap();
    assert_eq!(
        scope.get("selectors"),
        Some(&JsonValue::Array(vec![JsonValue::from("src")]))
    );
    let entries = field(&outcome.payload, "entries").as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(sink.blobs.len(), 1); // only src/a.rs was read
}

#[test]
fn scope_normalization_refusals_match_js() {
    assert_eq!(normalize_scope_selectors(None).unwrap(), None);
    let err = normalize_scope_selectors(Some(vec![])).unwrap_err();
    assert_eq!(err.code, "files/empty-scope", "{err}");
    let err = normalize_scope_selectors(Some(vec!["../up".into()])).unwrap_err();
    assert_eq!(err.code, "files/scope-escapes-root", "{err}");
    let err = normalize_scope_selectors(Some(vec!["/abs".into()])).unwrap_err();
    assert_eq!(err.code, "files/scope-escapes-root", "{err}");
    let err = normalize_scope_selectors(Some(vec!["./ ".into()])).unwrap_err();
    assert_eq!(err.code, "files/bad-scope", "{err}");
    // Shell-shaped input normalizes to the POSIX spelling.
    assert_eq!(
        normalize_scope_selectors(Some(vec![" ./src/ ".into()])).unwrap(),
        Some(vec!["src".to_string()])
    );
    // The JS quirk preserved: a blank selector normalizes to "" which
    // selection reads as the whole root.
    assert_eq!(
        normalize_scope_selectors(Some(vec!["   ".into()])).unwrap(),
        Some(vec![String::new()])
    );
}

/// Root identity parity: first 32 hex chars of sha256 over the resolved,
/// lowercased path string (`rootIdentity`, files-lane.mjs:585-587).
#[test]
fn root_identity_matches_the_js_recipe() {
    let base = TempDir::new("identity");
    let identity = checkpoint_capture::root_identity(base.path());
    assert_eq!(identity.len(), 32);
    assert!(
        identity
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{identity} is not lowercase sha256 hex"
    );
    // Recompute the JS recipe by hand over the same lexical input.
    let lowered = base.path().to_string_lossy().to_lowercase();
    assert_eq!(identity, sha256_hex(lowered.as_bytes())[..32].to_string());
}
