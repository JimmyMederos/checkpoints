//! Answer reproducers — the pure-Rust re-computation of every expected
//! answer key the landed crates can express.
//!
//! Each reproducer reads the committed fixture store through
//! `checkpoint-history`'s read-only facade and renders the same wire shape
//! the generator captured (`gen/generate.mjs` is the specification of what
//! ran; `PROVENANCE.md` §"Answer conventions" is the shape law). A verb that
//! REFUSES is an answer too: errors are caught into `{thrown: {code, message,
//! detail?}}` exactly like the generator's `attempt`/`errorInfo`, and the
//! comparator ([`crate::compare`]) owns the matching rule.
//!
//! Keys the landed crates cannot express are [`Produced::Blocked`] with the
//! dependency that unblocks them — never faked, never silently skipped.
//!
//! Implemented here (the read-side crates deliberately do not carry them):
//!
//! - `list_heads_answer` — the heads listing over per-head storage, composed
//!   from `reachable_objects` (the same walk the collector uses) plus
//!   `divergence`.

use std::path::Path;

use checkpoint_diff::{diff_since_fork, Detail, DiffOptions};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;

use crate::expected::ExpectedDoc;
use crate::inventory::Fixture;

/// Dependency strings named on blocked rows (the CONFORMANCE.md legend).
pub const DEP_GENERATOR_SKIPPED: &str =
    "no Rust gap — the generator deliberately never ran this verb against this fixture";
pub const DEP_UNMAPPED: &str =
    "no reproducer registered for this answer key — investigate before it can gate";

/// What a reproducer produced for one answer key.
#[derive(Debug, Clone)]
pub enum Produced {
    /// A computed answer (including `{thrown: ...}` — a refusal is data).
    Answer(JsonValue),
    /// Not reproducible in pure Rust yet; the dependency that unblocks it.
    Blocked {
        dependency: &'static str,
        note: String,
    },
}

/// Answers the original engine gave about sealed environment values and state
/// cursors. ckpt no longer writes or opens those lanes, so these rows have
/// nothing to be compared with; every other row of the same fixtures is.
pub fn removed(fixture: &str, key: &str) -> Option<&'static str> {
    match (fixture, key) {
        ("full-lanes", "verify") => Some("opened the sealed values with their key"),
        ("full-lanes", "show_first") => Some("planned to restore the sealed values"),
        (
            "writer-lanes",
            "writer_lanes_env_shape"
            | "writer_lanes_env_open_roundtrip"
            | "writer_lanes_state_barrier"
            | "writer_lanes_state_window"
            | "writer_lanes_state_cursors",
        ) => Some("captured the env and state lanes"),
        _ => None,
    }
}

/// The generator's `errorInfo`: `{code, message, detail?}`. The code a
/// consumer sees on the caught error is the refusal code for typed errors
/// and the errno spelling for raw OS errors — `Error::code_string`
/// already reproduces exactly that. Typed refusals always carry `detail`
/// (possibly empty); raw OS errors never do.
fn thrown(err: &Error) -> JsonValue {
    let mut info = JsonObject::from([
        ("code", JsonValue::from(err.code_string())),
        ("message", JsonValue::from(err.to_string())),
    ]);
    if let Error::Checkpoint(checkpoint) = err {
        info.set("detail", JsonValue::Object(checkpoint.detail.clone()));
    }
    JsonValue::Object(JsonObject::from([("thrown", JsonValue::Object(info))]))
}

/// The generator's `attempt`: a refused verb is captured, not fatal.
fn attempt(
    store: &StoreReader,
    run: impl FnOnce(&StoreReader) -> Result<JsonValue, Error>,
) -> Produced {
    match run(store) {
        Ok(value) => Produced::Answer(value),
        Err(err) => Produced::Answer(thrown(&err)),
    }
}

/// Produce the Rust answer for one (fixture, key). Every key found in an
/// expected doc lands here; unknown keys are blocked, never skipped.
///
/// `work` is a fresh per-fixture scratch dir (the prove legs stage their
/// `into`/copy trees in it, under the generator's exact directory names, so
/// the `$WORK` token normalization reproduces the expected paths). Fixture
/// stores are NEVER written: prove-on-damaged runs against a throwaway copy
/// under `work`, exactly like the generator's `.work` discipline.
pub fn produce(fixture: &Fixture, key: &str, expected: &ExpectedDoc, work: &Path) -> Produced {
    let now = match expected.answer_now_ms() {
        Ok(now) => now,
        Err(reason) => {
            return Produced::Blocked {
                dependency: DEP_UNMAPPED,
                note: reason,
            }
        }
    };
    // A `{skipped}` whole answer is the generator saying it never ran this
    // verb against this fixture. That is corpus design, not a Rust gap — but
    // the corpus carries NO skipped gate-1 answers
    // (the damaged-store prove answers are captured through a throwaway
    // copy), so this branch firing on a gate-1-required key now FAILS the
    // gate instead of silently blocking it.
    if let Some(reason) = expected
        .answers()
        .ok()
        .and_then(|answers| answers.get(key))
        .and_then(|answer| answer.as_object())
        .and_then(|answer| answer.get("skipped"))
        .and_then(JsonValue::as_str)
    {
        return Produced::Blocked {
            dependency: DEP_GENERATOR_SKIPPED,
            note: format!(
                "the generator deliberately did not run this verb against the fixture: {reason}"
            ),
        };
    }
    let store = StoreReader::new(&fixture.store_dir);
    match key {
        "records" => attempt(&store, records_answer),
        "heads" => attempt(&store, heads_answer),
        "list_heads" => attempt(&store, list_heads_answer),
        "log" => attempt(&store, |s| log_answer(s, None, false, now)),
        "log_all" => attempt(&store, |s| log_answer(s, None, true, now)),
        "log_experiment" => attempt(&store, |s| log_answer(s, Some("experiment"), false, now)),
        "journal_history" => attempt(&store, |s| journal_history_answer(s, false, now)),
        "journal_history_all" => attempt(&store, |s| journal_history_answer(s, true, now)),
        "journal_horizon" => attempt(&store, |s| journal_horizon_answer(s, now)),
        "graph" => attempt(&store, |s| graph_answer(s, now)),
        "reachability" => attempt(&store, |s| reachability_answer(s, now)),
        "fork_point_c1_vs_c2" => attempt(&store, fork_point_c1_vs_c2_answer),
        "fork_point_main_vs_side" => attempt(&store, fork_point_main_vs_side_answer),
        "show" => attempt(&store, |s| show_answer(s, None)),
        "show_first" => attempt(&store, show_first_answer),
        "read_lane_future" => attempt(&store, read_lane_future_answer),
        "writer_config_integrity" => writer_config_integrity_answer(expected, work),
        "writer_blob_hashes" => writer_blob_hashes_answer(expected, work),
        "writer_manifest_hash" => writer_manifest_hash_answer(expected, work),
        "writer_record_id" | "writer_record_serial" | "writer_record_integrity" => {
            writer_record_answer(key, expected, work)
        }
        "writer_lanes_record_id"
        | "writer_lanes_record_integrity"
        | "writer_lanes_serial"
        | "writer_lanes_lane_entries" => writer_lanes_identity_answer(key, fixture, expected, work),
        "writer_lanes_files_entry" | "writer_lanes_files_entry_count" => {
            writer_lanes_reconstruction_answer(key, expected, work)
        }
        "diff_c1_to_c2_files" => attempt(&store, |s| diff_c1_to_c2(s, Detail::Files)),
        "diff_c1_to_c2_hunks" => attempt(&store, |s| diff_c1_to_c2(s, Detail::Hunks)),
        "diff_since_fork" => attempt(&store, |s| {
            // The generator called `diffCheckpoints({from: "side", to: "main",
            // sinceFork: true, detail: FILES})` — head-name refs, files detail.
            let options = DiffOptions {
                detail: Detail::Files,
                ..DiffOptions::default()
            };
            diff_since_fork(s, Some("side"), Some("main"), &options)
        }),
        "verify" | "verify_without_key" => attempt(&store, |s| verify_answer(s, now)),
        "prove" | "prove_no_files_lane" => prove_answer(&store, &fixture.name, work, now),
        "prove_on_copy" => prove_on_copy_answer(fixture, work, now),
        "prove_damaged_copy" => prove_damaged_copy_answer(fixture, work, now),
        other => Produced::Blocked {
            dependency: DEP_UNMAPPED,
            note: format!("answer key {other:?} is not in the conformance mapping"),
        },
    }
}

/// `js_field` for the plain-object case: `obj[key]`, undefined when absent or
/// the value is no object.
mod graph_answers;
mod prove_answers;
mod read_answers;
mod semantics;
mod writer_answers;

use graph_answers::{
    diff_c1_to_c2, fork_point_c1_vs_c2_answer, fork_point_main_vs_side_answer, reachability_answer,
    read_lane_future_answer, show_answer, show_first_answer,
};
use prove_answers::{prove_answer, prove_damaged_copy_answer, prove_on_copy_answer, verify_answer};
use read_answers::{
    graph_answer, heads_answer, journal_history_answer, journal_horizon_answer, list_heads_answer,
    log_answer, records_answer,
};
use writer_answers::{
    writer_blob_hashes_answer, writer_config_integrity_answer, writer_lanes_identity_answer,
    writer_lanes_reconstruction_answer, writer_manifest_hash_answer, writer_record_answer,
};
