//! Executable freeze for the public `describe` surface.

use checkpoint_reconcile::announce::ManifestEntry;
use checkpoint_reconcile::announce::{RefusalKind, RefusedWrite};
use checkpoint_reconcile::describe::{
    self, AnnouncedTotals, EmptiedReport, MeasurementFailure, RestoreInspection, RestoreIntent,
    RestorePhase, WriteDescription,
};
use checkpoint_reconcile::{Announcement, LiveTreeAuthority};
use std::path::{Path, PathBuf};

#[test]
// The complexity is the contract: aliases would stop pinning the exported
// functions' complete argument and return shapes at this call site.
#[allow(clippy::type_complexity)]
fn frozen_describe_callable_surface_compiles() {
    let _: fn(
        &Announcement,
        Option<&checkpoint_format::JsonValue>,
    ) -> Result<checkpoint_format::JsonValue, checkpoint_format::CheckpointError> =
        checkpoint_reconcile::frozen_announcement_json;
    let _: fn(&LiveTreeAuthority, &str, &[String], Option<&Path>, &[PathBuf]) -> Announcement =
        checkpoint_reconcile::describe_delete_set;
    let _: fn(
        &LiveTreeAuthority,
        &[ManifestEntry],
        Option<&Path>,
        &[PathBuf],
        &[(String, String)],
        &[(String, String)],
    ) -> std::io::Result<WriteDescription> = checkpoint_reconcile::describe_write_set;
    let _: fn(&LiveTreeAuthority, &[String], &[ManifestEntry]) -> std::io::Result<EmptiedReport> =
        describe::derive_emptied_directories;
    let _: fn(&EmptiedReport, &mut Announcement) = describe::apply_emptied_report;
    let _: fn(&WriteDescription, &mut Announcement) = WriteDescription::apply_to;
    let _: fn(&Path, &RestoreIntent) -> Result<(), checkpoint_format::CheckpointError> =
        checkpoint_reconcile::record_intent;
    let _: fn(&Path) -> std::io::Result<RestoreInspection> = checkpoint_reconcile::inspect_intent;
    let _: fn(
        &RestoreIntent,
    ) -> Result<checkpoint_format::JsonValue, checkpoint_format::CheckpointError> =
        RestoreIntent::to_json;
    let _: fn(&RestoreIntent) -> Result<(), String> = RestoreIntent::validate;
    let _: fn(&RestoreInspection) -> bool = RestoreInspection::blocks_fresh_restore;
    let _: fn(&RestoreInspection) -> Option<RestorePhase> = RestoreInspection::phase;
    let _: fn(RestorePhase) -> &'static str = RestorePhase::as_str;
    let _: fn(&checkpoint_fs::PlatformRootedDir, &str, &str) -> Result<bool, MeasurementFailure> =
        describe::measure_content;

    assert_eq!(describe::RESTORE_INTENT_FILE, "restore-intent.json");
    assert_eq!(describe::RECORD_TYPE, "checkpoint-restore-intent");
}

#[test]
fn frozen_describe_data_shapes_compile() {
    let _: Option<checkpoint_reconcile::AnnouncedTotals> = None;
    let _: Option<checkpoint_reconcile::RestoreInspection> = None;
    let _: Option<checkpoint_reconcile::RestoreIntent> = None;
    let _: Option<checkpoint_reconcile::RestorePhase> = None;

    let totals = AnnouncedTotals {
        count: 1,
        total_bytes: 2,
        overwrite_count: 3,
        overwrite_bytes: 4,
    };
    let intent = RestoreIntent {
        phase: RestorePhase::Rescued,
        root: String::new(),
        root_id: String::new(),
        rescue_ref: String::new(),
        rescue_head: None,
        announced: totals,
        confirmed_unusual: false,
        unusual_reasons: Vec::new(),
        planned_deletes: Vec::new(),
        planned_writes: Vec::new(),
        plan_digest: None,
        started_at: String::new(),
        finished_at: None,
        lineage: None,
    };
    let _ = RestorePhase::Deleting;
    let _ = RestorePhase::Writing;
    let complete = RestorePhase::Complete;
    let _ = RestoreInspection::None;
    let _ = RestoreInspection::Incomplete(Box::new(intent.clone()));
    let _ = RestoreInspection::Complete(Box::new(intent));
    let _ = RestoreInspection::Unreadable {
        reason: String::new(),
    };

    let description = WriteDescription::default();
    let WriteDescription {
        overwrites,
        classified,
        creates,
        relinks,
        verified_count,
        mode_repairs,
        blocked_writes,
        write_refused,
        protected_by_boundary,
        inert_by_boundary,
    } = description;
    let _ = (
        overwrites,
        classified,
        creates,
        relinks,
        verified_count,
        mode_repairs,
        blocked_writes,
        write_refused,
        protected_by_boundary,
        inert_by_boundary,
        complete,
    );

    fn consume_failure(value: MeasurementFailure) {
        match value {
            MeasurementFailure::Content(error) | MeasurementFailure::Structural(error) => {
                let _ = error;
            }
            MeasurementFailure::Vanished => {}
        }
    }
    let _ = consume_failure as fn(MeasurementFailure);

    fn consume_phase(value: RestorePhase) {
        match value {
            RestorePhase::Rescued
            | RestorePhase::Deleting
            | RestorePhase::Writing
            | RestorePhase::Complete => {}
        }
    }
    fn consume_inspection(value: RestoreInspection) {
        match value {
            RestoreInspection::None => {}
            RestoreInspection::Incomplete(intent) | RestoreInspection::Complete(intent) => {
                let _ = intent;
            }
            RestoreInspection::Unreadable { reason } => {
                let _ = reason;
            }
        }
    }
    let _ = consume_phase as fn(RestorePhase);
    let _ = consume_inspection as fn(RestoreInspection);
}

#[test]
fn cleanup_children_cannot_be_public_modules() {
    let source = include_str!("../src/describe.rs");
    for owner in ["observation", "husks", "intent", "measurement"] {
        assert!(
            source
                .lines()
                .any(|line| line.trim() == format!("mod {owner};")),
            "cleanup owner {owner} must have an exact private declaration"
        );
        assert!(
            !source.lines().any(|line| {
                let line = line.trim();
                line == format!("pub mod {owner};") || line == format!("pub(crate) mod {owner};")
            }),
            "cleanup owner {owner} must remain private"
        );
    }
}

#[test]
fn frozen_announcement_boundary_escape_and_root_override_shape_is_exact() {
    let announcement = Announcement {
        protected_by_boundary: vec![(".git/config".into(), ".git".into())],
        inert_by_boundary: vec![("state/value".into(), "state-lane-floor".into())],
        write_refused: vec![RefusedWrite {
            path: "../escape".into(),
            kind: RefusalKind::OutsideRoot(PathBuf::from("/outside")),
        }],
        ..Announcement::default()
    };
    let override_row = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
        (
            "expected_root_id",
            checkpoint_format::JsonValue::from("expected"),
        ),
        (
            "actual_root_id",
            checkpoint_format::JsonValue::from("actual"),
        ),
        (
            "captured_for",
            checkpoint_format::JsonValue::from("captured"),
        ),
    ]));
    let wire =
        checkpoint_reconcile::frozen_announcement_json(&announcement, Some(&override_row)).unwrap();
    let object = wire.as_object().unwrap();
    assert_eq!(
        object.get("protected_by_boundary"),
        Some(&checkpoint_format::JsonValue::Array(vec![
            checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
                ("path", checkpoint_format::JsonValue::from(".git/config")),
                ("boundary", checkpoint_format::JsonValue::from(".git")),
            ]))
        ]))
    );
    assert_eq!(
        object.get("inert_by_boundary"),
        Some(&checkpoint_format::JsonValue::Array(vec![
            checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
                ("path", checkpoint_format::JsonValue::from("state/value")),
                (
                    "reason",
                    checkpoint_format::JsonValue::from("protected boundary"),
                ),
            ]))
        ]))
    );
    assert_eq!(
        object
            .get("write_refused")
            .and_then(checkpoint_format::JsonValue::as_array)
            .unwrap()[0]
            .as_object()
            .unwrap()
            .get("state"),
        Some(&checkpoint_format::JsonValue::from("escaped"))
    );
    assert_eq!(object.get("root_override"), Some(&override_row));
}
