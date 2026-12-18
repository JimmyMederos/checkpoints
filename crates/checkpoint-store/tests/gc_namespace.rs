//! Direct-library legacy receipt recognition, also runnable on exact pre-fix GC.

#[path = "gc/namespace_support.rs"]
mod support;

use checkpoint_format::JsonObject;
use checkpoint_store::{garbage_collect, GcRequest};
use std::ffi::OsString;
use std::sync::Mutex;
use support::{run_case, Case, Fixture, NOW, PROJECT};

struct Clock(Option<OsString>);

impl Drop for Clock {
    fn drop(&mut self) {
        match self.0.take() {
            Some(previous) => std::env::set_var("CHECKPOINT_RS_NOW_MS", previous),
            None => std::env::remove_var("CHECKPOINT_RS_NOW_MS"),
        }
    }
}

fn collect(fixture: &Fixture) -> JsonObject {
    static ENVIRONMENT: Mutex<()> = Mutex::new(());
    let _serial = ENVIRONMENT
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _clock = Clock(std::env::var_os("CHECKPOINT_RS_NOW_MS"));
    std::env::set_var("CHECKPOINT_RS_NOW_MS", NOW);
    garbage_collect(GcRequest {
        root: fixture.root.to_path_buf(),
        consented: true,
        project_id: Some(PROJECT.to_string()),
    })
    .expect("supported collector must recover/mark/sweep, not refuse at startup")
    .payload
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
