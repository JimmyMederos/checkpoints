//! GC reclaims leftover staging files under `tmp/`: only the engine's own
//! staging names, only when old, never a lock file, a directory or a link.

#[allow(dead_code)]
#[path = "gc/support.rs"]
mod support;

use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::{garbage_collect, GcRequest};

/// Year 2100 in ms: every file on disk is days old by then.
const FAR_FUTURE: &str = "4102444800000";

const OLD_PACK: &str = "pack-1a2b-0123456789abcdef.tmp";
const OLD_LOOSE: &str = "files-1a2b-fedcba9876543210.tmp";
const LOCK_FILE: &str = "lock-release-1a2b-0123456789abcdef.tmp";
const STRANGER: &str = "notes.txt";
const PROBE: &str = "write-probe.tmp";
const DIR_LOOKALIKE: &str = "pack-1a2b-aaaaaaaaaaaaaaaa.tmp";

fn gc(root: &Path, consented: bool, clock: &str) -> checkpoint_store::GcOutcome {
    support::with_clock(clock, || {
        garbage_collect(GcRequest {
            root: root.to_path_buf(),
            consented,
            project_id: None,
        })
    })
    .unwrap()
}

fn setup(root: &Path) {
    let tmp = root.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join(OLD_PACK), vec![7u8; 1 << 20]).unwrap();
    std::fs::write(tmp.join(OLD_LOOSE), b"half a blob").unwrap();
    std::fs::write(tmp.join(LOCK_FILE), b"").unwrap();
    std::fs::write(tmp.join(STRANGER), b"mine").unwrap();
    std::fs::write(tmp.join(PROBE), b"probe").unwrap();
    std::fs::create_dir_all(tmp.join(DIR_LOOKALIKE)).unwrap();
}

fn cleanup(payload: &JsonObject) -> Option<&JsonObject> {
    payload.get("tmp_cleanup").and_then(JsonValue::as_object)
}

fn names(report: &JsonObject) -> Vec<String> {
    let Some(JsonValue::Array(rows)) = report.get("files") else {
        panic!("no files array");
    };
    let mut out: Vec<String> = rows
        .iter()
        .map(|row| {
            row.as_object()
                .and_then(|row| row.get("name"))
                .and_then(JsonValue::as_str)
                .unwrap()
                .to_string()
        })
        .collect();
    out.sort();
    out
}

#[test]
fn a_sweep_removes_only_old_engine_staging_files() {
    let root = support::fixture();
    setup(&root);
    let tmp = root.join("tmp");

    let outcome = gc(&root, true, FAR_FUTURE);
    let report = cleanup(&outcome.payload).expect("tmp_cleanup reported");
    assert_eq!(
        names(report),
        vec![OLD_LOOSE.to_string(), OLD_PACK.to_string()]
    );
    assert_eq!(report.get("swept"), Some(&JsonValue::Bool(true)));
    assert!(outcome
        .lines
        .iter()
        .any(|line| line.contains("Removed 2 leftover staging file(s)")));

    assert!(!tmp.join(OLD_PACK).exists());
    assert!(!tmp.join(OLD_LOOSE).exists());
    for kept in [LOCK_FILE, STRANGER, PROBE, DIR_LOOKALIKE] {
        assert!(tmp.join(kept).exists(), "{kept} must stay");
    }
    // No transition husks are left behind either.
    let husks: Vec<_> = std::fs::read_dir(&tmp)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("swept-"))
        .collect();
    assert!(husks.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_young_staging_file_is_never_touched() {
    let root = support::fixture();
    setup(&root);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .to_string();
    let outcome = gc(&root, true, &now_ms);
    assert!(cleanup(&outcome.payload).is_none());
    assert!(root.join("tmp").join(OLD_PACK).exists());
    assert!(root.join("tmp").join(OLD_LOOSE).exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_preview_reports_but_deletes_nothing() {
    let root = support::fixture();
    setup(&root);
    let outcome = gc(&root, false, FAR_FUTURE);
    let report = cleanup(&outcome.payload).expect("preview reports stale staging");
    assert_eq!(
        names(report),
        vec![OLD_LOOSE.to_string(), OLD_PACK.to_string()]
    );
    assert_eq!(report.get("swept"), Some(&JsonValue::Bool(false)));
    assert!(root.join("tmp").join(OLD_PACK).exists());
    assert!(root.join("tmp").join(OLD_LOOSE).exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_staging_named_symlink_is_left_alone_and_its_target_survives() {
    let root = support::fixture();
    let tmp = root.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let outside = root.join("outside-target");
    std::fs::write(&outside, b"precious").unwrap();
    let link = tmp.join("pack-1a2b-0123456789abcdef.tmp");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let outcome = gc(&root, true, FAR_FUTURE);
    assert!(cleanup(&outcome.payload).is_none());
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read(&outside).unwrap(), b"precious");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_leftover_swept_husk_is_reclaimed_not_skipped() {
    let root = support::fixture();
    let tmp = root.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let empty_husk = "swept-1a2b-0123456789abcdef.tmp";
    let nonempty_husk = "swept-1a2b-fedcba9876543210.tmp";
    std::fs::write(tmp.join(empty_husk), b"").unwrap();
    std::fs::write(tmp.join(nonempty_husk), b"interrupted before marker swap").unwrap();

    let preview = gc(&root, false, FAR_FUTURE);
    let preview_report = cleanup(&preview.payload).expect("preview finds swept husks");
    assert_eq!(
        names(preview_report),
        vec![empty_husk.to_string(), nonempty_husk.to_string()]
    );

    let outcome = gc(&root, true, FAR_FUTURE);
    let report = cleanup(&outcome.payload).expect("sweep reports reclaimed husks");
    assert_eq!(
        names(report),
        vec![empty_husk.to_string(), nonempty_husk.to_string()]
    );
    assert_eq!(report.get("swept"), Some(&JsonValue::Bool(true)));
    let skipped = report
        .get("skipped")
        .and_then(JsonValue::as_array)
        .expect("skipped array");
    assert!(
        skipped.is_empty(),
        "swept-*.tmp husks must not collide with themselves: {skipped:?}"
    );
    assert!(!tmp.join(empty_husk).exists());
    assert!(!tmp.join(nonempty_husk).exists());
    let remaining: Vec<_> = std::fs::read_dir(&tmp)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(remaining.is_empty(), "leftover tmp entries: {remaining:?}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn hard_linked_stale_staging_file_keeps_outside_copy_intact() {
    let root = support::fixture();
    let tmp = root.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let stale_name = "pack-1a2b-0123456789abcdef.tmp";
    let stale_path = tmp.join(stale_name);
    let payload = b"stale staging payload bytes";
    std::fs::write(&stale_path, payload).unwrap();

    let outside = root.with_extension("tmp-backup");
    std::fs::create_dir_all(&outside).unwrap();
    let backup = outside.join(stale_name);
    std::fs::hard_link(&stale_path, &backup).unwrap();

    let outcome = gc(&root, true, FAR_FUTURE);
    let report = cleanup(&outcome.payload).expect("sweep removes stale staging file");
    assert_eq!(names(report), vec![stale_name.to_string()]);
    assert!(!stale_path.exists(), "stale staging file removed from tmp/");
    assert_eq!(
        std::fs::read(&backup).unwrap(),
        payload,
        "hard-linked outside copy of stale temp file must keep its bytes intact"
    );
    std::fs::remove_dir_all(outside).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn leftover_tmp_sweep_removal_marker_is_reclaimed_and_foreign_marker_is_kept() {
    let root = support::fixture();
    let tmp = root.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let swept_marker = "marker.swept-1a2b-0123456789abcdef.tmp.2c3d-fedcba9876543210.tmp";
    let foreign_marker = "marker.other-1a2b-0123456789abcdef.tmp.2c3d-fedcba9876543210.tmp";
    std::fs::write(tmp.join(swept_marker), b"").unwrap();
    std::fs::write(tmp.join(foreign_marker), b"foreign").unwrap();

    let outcome = gc(&root, true, FAR_FUTURE);
    let report = cleanup(&outcome.payload).expect("sweep reclaims its own stale removal marker");
    assert_eq!(names(report), vec![swept_marker.to_string()]);
    assert!(
        !tmp.join(swept_marker).exists(),
        "stale marker.swept-*.tmp leftover must be reclaimed"
    );
    assert_eq!(
        std::fs::read(tmp.join(foreign_marker)).unwrap(),
        b"foreign",
        "markers not owned by tmp_sweep must not be deleted"
    );
    std::fs::remove_dir_all(root).unwrap();
}
