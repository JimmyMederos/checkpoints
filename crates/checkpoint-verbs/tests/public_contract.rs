//! Executable Wave 6 take public API and private ownership snapshot.

use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_restore::announce::{Announcement, Assessment, DeleteThresholds};
use checkpoint_store::Publisher;
use checkpoint_verbs::take::{render_take, take_files, take_sentence, TakeOutcome};

#[test]
fn load_outcome_carries_engine_owned_head_and_summary_evidence() {
    fn fields(outcome: checkpoint_verbs::load::LoadOutcome) {
        let _: JsonObject = outcome.head;
        let _: Option<JsonObject> = outcome.summary;
        let _: JsonObject = outcome.files;
    }
    let _: fn(checkpoint_verbs::load::LoadOutcome) = fields;

    fn planned_fields(plan: checkpoint_verbs::plan::PlannedRestore) {
        let _: JsonObject = plan.wire;
    }
    let _: fn(checkpoint_verbs::plan::PlannedRestore) = planned_fields;
}

#[test]
#[allow(clippy::type_complexity)]
fn frozen_take_signatures_and_outcome_shape_compile() {
    let _: fn(
        &Publisher,
        &str,
        Option<&Path>,
        &[&str],
        bool,
        bool,
        bool,
        bool,
        DeleteThresholds,
    ) -> Result<TakeOutcome, CheckpointError> = take_files;
    let _: fn(&str, &Path, usize, &Announcement) -> String = take_sentence;
    let _: fn(
        &str,
        &Path,
        &[String],
        usize,
        usize,
        &[String],
        &Announcement,
        &Assessment,
    ) -> Vec<String> = render_take;

    fn outcome_fields(outcome: TakeOutcome) {
        let _: bool = outcome.dry_run;
        let _: String = outcome.from_ref;
        let _: String = outcome.from_id;
        let _: PathBuf = outcome.root;
        let _: Vec<String> = outcome.selectors;
        let _: Vec<(String, usize)> = outcome.per_selector;
        let _: Vec<String> = outcome.taking;
        let _: usize = outcome.deletes;
        let _: usize = outcome.executed_deleted;
        let _: Vec<String> = outcome.left_alone;
        let _: String = outcome.sentence;
        let _: Vec<String> = outcome.lines;
        let _: Option<Announcement> = outcome.announcement;
        let _: Option<Assessment> = outcome.assessment;
        let _: Option<String> = outcome.rescue_ref;
        let _: Option<String> = outcome.rescue_head;
        let _: usize = outcome.written;
        let _: usize = outcome.verified;
    }
    let _: fn(TakeOutcome) = outcome_fields;
}

#[test]
fn take_cleanup_modules_are_exactly_private() {
    let source = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("take.rs"),
    )
    .expect("read take owner");
    for module in ["render", "selection"] {
        assert!(source
            .lines()
            .any(|line| line.trim() == format!("mod {module};")));
        assert!(!source
            .lines()
            .any(|line| line.trim() == format!("pub mod {module};")));
    }
}
