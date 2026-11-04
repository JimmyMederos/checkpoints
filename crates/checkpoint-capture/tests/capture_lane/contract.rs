//! Payload shape, byte ceilings, ordering, scope and root identity contracts.

use std::time::{Duration, UNIX_EPOCH};

use checkpoint_capture::{
    capture_files, normalize_scope_selectors, CaptureRequest, MemorySink, MAX_CAPTURE_FILE_BYTES,
};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::StdRootedDir;

use super::support::{field, sha256_hex, TempDir};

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
        root_path.join(".ckptignore"),
        b"# comments dropped\nnotes.md\n",
    )
    .unwrap();
    std::fs::set_permissions(
        root_path.join(".ckptignore"),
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
    ignore.set("source", JsonValue::from(".ckptignore"));
    ignore.set(
        "patterns",
        JsonValue::Array(vec![JsonValue::from("notes.md")]),
    );
    expected.set("ignore", JsonValue::Object(ignore));
    // NO scope field at all — omitted entirely when whole-root.
    // UTF-16 sort: ".ckptignore" < "link" < "run.sh" < "src/lib.rs".
    expected.set(
        "entries",
        JsonValue::Array(vec![
            JsonValue::Object({
                let mut row = JsonObject::new();
                row.set("path", JsonValue::from(".ckptignore"));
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

/// The per-file ceiling refuses by name via an INJECTED smaller limit,
/// and a file exactly at the limit is admitted.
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
        Some(&JsonValue::from(".ckptignore"))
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
    // A blank selector normalizes to "" which
    // selection reads as the whole root.
    assert_eq!(
        normalize_scope_selectors(Some(vec!["   ".into()])).unwrap(),
        Some(vec![String::new()])
    );
}

/// Root identity parity: first 32 hex chars of sha256 over the resolved,
/// lowercased path string.
#[test]
fn root_identity_matches_the_js_recipe() {
    let base = TempDir::new("identity");
    let identity = checkpoint_capture::legacy_root_identity(base.path());
    assert!(checkpoint_capture::is_legacy_root_identity(&identity));
    assert_eq!(identity.len(), 32);
    assert!(
        identity
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{identity} is not lowercase sha256 hex"
    );
    // Recompute the legacy recipe by hand over the same lexical input.
    let lowered = base.path().to_string_lossy().to_lowercase();
    assert_eq!(identity, sha256_hex(lowered.as_bytes())[..32].to_string());
}

/// The current identity is distinguishable from a legacy one, so the two can
/// never compare equal, and it hashes the canonical path without folding.
#[test]
fn root_identity_is_prefixed_canonical_and_never_equal_to_a_legacy_one() {
    let base = TempDir::new("identity-v2");
    let identity = checkpoint_capture::root_identity(base.path());
    assert!(identity.starts_with("r2-"), "{identity}");
    assert_eq!(identity.len(), 3 + 32);
    assert!(!checkpoint_capture::is_legacy_root_identity(&identity));
    assert_ne!(
        identity,
        checkpoint_capture::legacy_root_identity(base.path())
    );
    let canonical = std::fs::canonicalize(base.path()).unwrap();
    let want = sha256_hex(canonical.to_string_lossy().as_bytes());
    assert_eq!(identity, format!("r2-{}", &want[..32]));
}

#[test]
fn timestamp_public_paths_preserve_milliseconds_and_pre_epoch_clamp() {
    let after = UNIX_EPOCH + Duration::from_millis(951_782_400_007);
    assert_eq!(
        checkpoint_capture::iso8601_utc(after),
        "2000-02-29T00:00:00.007Z"
    );
    assert_eq!(
        checkpoint_capture::payload::iso8601_utc(after),
        "2000-02-29T00:00:00.007Z"
    );
    let before = UNIX_EPOCH - Duration::from_millis(1);
    assert_eq!(
        checkpoint_capture::iso8601_utc(before),
        "1970-01-01T00:00:00.000Z"
    );
    assert_eq!(
        checkpoint_capture::payload::iso8601_utc(before),
        "1970-01-01T00:00:00.000Z"
    );
}

/// Two directories whose paths differ only by case are different roots on a
/// case-sensitive volume. A false "same root" lets a restore or an inherited
/// policy act on the wrong directory, so the identity must not fold case.
#[test]
fn case_variant_sibling_directories_have_different_root_identities() {
    let base = TempDir::new("identity-case");
    let lower = base.path().join("proj");
    let upper = base.path().join("PROJ");
    std::fs::create_dir(&lower).unwrap();
    if std::fs::create_dir(&upper).is_err() {
        return; // a case-insensitive volume: the two names are one directory
    }
    assert_ne!(
        checkpoint_capture::root_identity(&lower),
        checkpoint_capture::root_identity(&upper)
    );
    // The same directory reached through a symlink is the same root.
    let link = base.path().join("link");
    std::os::unix::fs::symlink(&lower, &link).unwrap();
    assert_eq!(
        checkpoint_capture::root_identity(&lower),
        checkpoint_capture::root_identity(&link)
    );
}
