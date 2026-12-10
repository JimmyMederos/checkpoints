//! Pending-run recovery re-checks `gc/<run>/removals/` after its plan is made
//! (Pass 2). Any removal marker that appeared or changed since the first scan
//! (Pass 1) refuses: the plan no longer describes the run, and closing it could
//! leave foreign bytes for pruning or record a restorable object as swept.

use std::path::{Path, PathBuf};

use checkpoint_format::{sha256_hex, stringify_plain_json, JsonObject, JsonValue};

use super::authority::{clear_pause_env, paused_gc, wait_for};
use super::support::{fixture, with_clock};

const PAUSE: &str = "gc:transition-validated-before-restore";

/// A pending run with one stranded, validated blob transition (so recovery
/// reaches [`PAUSE`] after Pass 1) plus the blob decisions `others`.
fn pending_run(root: &Path, run: &str, others: &[&str]) -> PathBuf {
    let run_dir = root.join("gc").join(run);
    std::fs::create_dir_all(run_dir.join("removals")).unwrap();
    let staged_bytes = format!("stranded blob for {run}");
    let staged_id = sha256_hex(staged_bytes.as_bytes());
    let mut rows = String::new();
    for id in std::iter::once(staged_id.as_str()).chain(others.iter().copied()) {
        let row = JsonValue::Object(JsonObject::from([
            ("verdict", JsonValue::from("collectable")),
            ("kind", JsonValue::from("blob")),
            ("id", JsonValue::from(id)),
        ]));
        rows.push_str(&stringify_plain_json(&row).unwrap());
        rows.push('\n');
    }
    std::fs::write(run_dir.join("decisions.jsonl"), rows).unwrap();
    std::fs::write(
        run_dir.join("removals").join(format!("blob-{staged_id}")),
        staged_bytes,
    )
    .unwrap();
    run_dir
}

/// Run GC paused at [`PAUSE`], apply `between` (between the passes), release,
/// and return the GC result.
fn gc_with_change_between_passes(
    root: &Path,
    between: impl FnOnce(),
) -> Result<checkpoint_store::GcOutcome, checkpoint_format::CheckpointError> {
    let signal = root.with_extension("marker-signal");
    let release = root.with_extension("marker-release");
    std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
    std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
    let child = paused_gc(root.to_path_buf(), PAUSE);
    wait_for(&signal);
    between();
    std::fs::write(&release, b"release\n").unwrap();
    let result = child.join().unwrap();
    clear_pause_env();
    let _ = std::fs::remove_file(signal);
    let _ = std::fs::remove_file(release);
    result
}

fn assert_refused_open(
    result: Result<checkpoint_store::GcOutcome, checkpoint_format::CheckpointError>,
    run_dir: &Path,
    what: &str,
) {
    let error = match result {
        Ok(_) => panic!("{what}: recovery closed a run whose markers changed between passes"),
        Err(error) => error,
    };
    assert_eq!(error.code, "gc/cannot-assess", "{what}: {error}");
    assert!(!run_dir.join("done.json").exists(), "{what}");
}

/// (a) A marker Pass 1 verified is overwritten IN PLACE before Pass 2: same
/// name, same identity (dev, ino), foreign bytes. Recovery must refuse rather
/// than skip it as already verified, and the foreign bytes stay put.
#[test]
fn marker_overwritten_in_place_between_passes_refuses() {
    for same_length in [false, true] {
        with_clock("4102444800000", || {
            let root = fixture();
            let genuine = b"genuine finished blob";
            let id = sha256_hex(genuine);
            let run_dir = pending_run(&root, "marker-in-place", &[&id]);
            std::fs::write(run_dir.join("removals").join(format!("blob-{id}")), b"").unwrap();
            let marker = run_dir
                .join("removals")
                .join(format!("marker.blob-{id}.1a2b-0123456789abcdef.tmp"));
            std::fs::write(&marker, genuine).unwrap();
            let before = checkpoint_fs::file_id(&std::fs::File::open(&marker).unwrap()).unwrap();
            let foreign: &[u8] = if same_length {
                b"FOREIGN finished blob"
            } else {
                b"foreign bytes written into the marker in place"
            };
            assert_eq!(foreign.len() == genuine.len(), same_length);

            let result = gc_with_change_between_passes(&root, || {
                if same_length {
                    // Let a coarse timestamp clock tick, so only the bytes
                    // and times (not the length) tell the write apart.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&marker)
                    .unwrap();
                file.write_all(foreign).unwrap();
                file.sync_all().unwrap();
            });
            let after = checkpoint_fs::file_id(&std::fs::File::open(&marker).unwrap()).unwrap();
            assert_eq!(
                before, after,
                "the overwrite must keep the marker's identity"
            );
            assert_refused_open(result, &run_dir, &format!("same_length={same_length}"));
            assert_eq!(std::fs::read(&marker).unwrap(), foreign);
            std::fs::remove_dir_all(root).unwrap();
        });
    }
}

/// (b) A valid stranded marker (its target absent) arrives after Pass 1. Pass
/// 1's plan has no restore for it, so closing the run would lose the object:
/// recovery must refuse, and the marker keeps its bytes.
#[test]
fn stranded_marker_arriving_between_passes_refuses() {
    with_clock("4102444800000", || {
        let root = fixture();
        let late = b"late stranded blob that must not be dropped";
        let id = sha256_hex(late);
        let run_dir = pending_run(&root, "marker-late", &[&id]);
        let marker = run_dir
            .join("removals")
            .join(format!("marker.blob-{id}.1a2b-0123456789abcdef.tmp"));

        let result = gc_with_change_between_passes(&root, || {
            std::fs::write(&marker, late).unwrap();
        });
        assert_refused_open(result, &run_dir, "late stranded marker");
        assert_eq!(std::fs::read(&marker).unwrap(), late);
        assert!(!root.join("objects").join(&id[..2]).join(&id).exists());
        std::fs::remove_dir_all(root).unwrap();
    });
}

/// (b, 0-byte) A 0-byte marker for the canonical empty blob arrives after
/// Pass 1 with `blob-e3b0…` absent: it could be the only copy of the empty
/// blob, so it is not a harmless pre-swap temp file here either.
#[test]
fn empty_blob_marker_arriving_between_passes_refuses() {
    with_clock("4102444800000", || {
        let root = fixture();
        let empty = sha256_hex(b"");
        let run_dir = pending_run(&root, "marker-late-empty", &[&empty]);
        let marker = run_dir
            .join("removals")
            .join(format!("marker.blob-{empty}.1a2b-0123456789abcdef.tmp"));

        let result = gc_with_change_between_passes(&root, || {
            std::fs::write(&marker, b"").unwrap();
        });
        assert_refused_open(result, &run_dir, "late empty-blob marker");
        assert!(marker.is_file());
        std::fs::remove_dir_all(root).unwrap();
    });
}

/// Control: markers that do not change between the passes still recover.
#[test]
fn unchanged_markers_between_passes_still_recover() {
    with_clock("4102444800000", || {
        let root = fixture();
        let genuine = b"genuine finished blob, untouched";
        let id = sha256_hex(genuine);
        let run_dir = pending_run(&root, "marker-unchanged", &[&id]);
        std::fs::write(run_dir.join("removals").join(format!("blob-{id}")), b"").unwrap();
        std::fs::write(
            run_dir
                .join("removals")
                .join(format!("marker.blob-{id}.1a2b-0123456789abcdef.tmp")),
            genuine,
        )
        .unwrap();

        gc_with_change_between_passes(&root, || {}).unwrap();
        assert!(run_dir.join("done.json").is_file());
        std::fs::remove_dir_all(root).unwrap();
    });
}
