//! Compiled-CLI witnesses of legacy namespace scanning, with no schema change.

#[path = "../../checkpoint-store/tests/gc/namespace_support.rs"]
mod support;

use checkpoint_format::{parse_json, JsonObject};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use support::{run_case, Case, Fixture, NOW, PROJECT};

struct OwnedChild(Option<Child>);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn collect(fixture: &Fixture) -> JsonObject {
    let mut owned = OwnedChild(Some(
        Command::new(env!("CARGO_BIN_EXE_ckpt"))
            .args(["gc", "--yes", "--json", "--project", PROJECT, "--store"])
            .arg(&fixture.root)
            .env("CHECKPOINT_RS_NOW_MS", NOW)
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_CRASH_AT")
            .env_remove("CHECKPOINT_ALLOW_PAUSE_POINTS")
            .env_remove("CHECKPOINT_PAUSE_AT")
            .env_remove("CHECKPOINT_PAUSE_SIGNAL")
            .env_remove("CHECKPOINT_PAUSE_RELEASE")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn compiled ckpt"),
    ));
    let deadline = Instant::now() + Duration::from_secs(30);
    let timed_out = loop {
        let child = owned.0.as_mut().unwrap();
        if child.try_wait().expect("poll owned ckpt").is_some() {
            break false;
        }
        if Instant::now() >= deadline {
            // A natural exit can race kill. Reap before attempting pipe reads.
            let _ = child.kill();
            child.wait().expect("reap timed-out owned ckpt");
            break true;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let output = owned
        .0
        .take()
        .unwrap()
        .wait_with_output()
        .expect("read exited ckpt output");
    assert!(
        !timed_out,
        "owned CLI timed out (killed/reaped): {output:?}"
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "supported CLI must finish collection: {output:?}"
    );
    parse_json(std::str::from_utf8(&output.stdout).expect("UTF-8 output"))
        .unwrap_or_else(|error| panic!("one JSON outcome required: {error:?}; {output:?}"))
        .into_object()
        .expect("GC outcome object")
}

#[test]
fn sibling_receipt_sidecar_is_preserved_by_successful_gc() {
    run_case(Case::Sibling, collect);
}

#[test]
fn inside_gc_receipts_recover_record_blob_and_full_pack() {
    run_case(Case::InsideGc, collect);
}

#[test]
fn version_looking_run_name_does_not_isolate_receipts() {
    run_case(Case::VersionedRun, collect);
}

#[test]
fn record_type_and_version_fields_do_not_isolate_receipts() {
    run_case(Case::VersionedRows, collect);
}

#[test]
fn readable_non_json_done_marker_skips_pending_recovery() {
    run_case(Case::ReadableDone, collect);
}
