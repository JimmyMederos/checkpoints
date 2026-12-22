//! Reachability, diff, lane, and show answers.

use checkpoint_diff::{diff_checkpoints, Detail, DiffOptions};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::error::Error;
use checkpoint_history::lanes::PlanRestore;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{find_fork_point, plan_restore, read_manifest, ReachableSet, WalkOutcome};

use super::semantics::{field, utf16_cmp};

pub(super) fn serialize_marked(set: &ReachableSet) -> JsonValue {
    let mut objects: Vec<JsonValue> = set
        .objects
        .iter()
        .map(|object| {
            let key = format!("{}:{}", object.kind.as_str(), object.id);
            let mut roots = object.roots.clone();
            roots.sort_by(|a, b| utf16_cmp(a, b));
            JsonValue::Object(JsonObject::from([
                ("key", JsonValue::from(key.clone())),
                ("kind", JsonValue::from(object.kind.as_str())),
                ("id", JsonValue::from(object.id.as_str())),
                ("bytes", JsonValue::Int(object.bytes as i64)),
                (
                    "roots",
                    JsonValue::Array(roots.iter().map(|r| JsonValue::from(r.as_str())).collect()),
                ),
            ]))
        })
        .collect();
    objects.sort_by(|a, b| {
        utf16_cmp(
            field(a, "key").and_then(JsonValue::as_str).unwrap_or(""),
            field(b, "key").and_then(JsonValue::as_str).unwrap_or(""),
        )
    });
    JsonValue::Object(JsonObject::from([
        ("complete", JsonValue::Bool(true)),
        ("records", JsonValue::Int(set.records)),
        (
            "roots",
            JsonValue::Array(set.roots.iter().map(|r| r.to_json()).collect()),
        ),
        ("objects", JsonValue::Array(objects)),
    ]))
}

pub(super) fn cannot_tell_json(reason: &str, detail: &JsonObject) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("complete", JsonValue::Bool(false)),
        ("reason", JsonValue::from(reason)),
        ("detail", JsonValue::Object(detail.clone())),
    ]))
}

/// `answers.reachability`: `{roots, reachable}` — roots with the RULED
/// horizon wired in; an incomplete root set skips the walk exactly as the
/// generator does (`{skipped: "root set incomplete"}`).
pub(super) fn reachability_answer(store: &StoreReader, now: f64) -> Result<JsonValue, Error> {
    let roots_outcome = store.roots(now)?;
    let (roots_json, roots_for_walk) = match &roots_outcome {
        WalkOutcome::Complete(collected) => (
            JsonValue::Object(JsonObject::from([
                ("complete", JsonValue::Bool(true)),
                (
                    "roots",
                    JsonValue::Array(collected.roots.iter().map(|r| r.to_json()).collect()),
                ),
                ("journal", JsonValue::Object(collected.journal.clone())),
            ])),
            Some(collected.roots.clone()),
        ),
        WalkOutcome::CannotTell { reason, detail } => (cannot_tell_json(reason, detail), None),
    };
    let reachable_json = match roots_for_walk {
        None => JsonValue::Object(JsonObject::from([(
            "skipped",
            JsonValue::from("root set incomplete"),
        )])),
        Some(roots) => match store.reachable(&roots)? {
            WalkOutcome::Complete(set) => serialize_marked(&set),
            WalkOutcome::CannotTell { reason, detail } => cannot_tell_json(&reason, &detail),
        },
    };
    Ok(JsonValue::Object(JsonObject::from([
        ("roots", roots_json),
        ("reachable", reachable_json),
    ])))
}

// ---- fork points ---------------------------------------------------------------

/// The ids the generator derived from the committed store: c2 is main's tip,
/// side's tip is the side head, c1 is c2's only parent.
pub(super) fn diff_fixture_ids(store: &StoreReader) -> Result<(String, String, String), Error> {
    let heads = store.heads.list()?;
    let tip_of = |name: &str| -> Result<String, Error> {
        heads
            .iter()
            .find(|head| field(head, "name").and_then(JsonValue::as_str) == Some(name))
            .and_then(|head| field(head, "checkpoint_id"))
            .and_then(JsonValue::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                checkpoint_history::error::refusal(
                    "conformance/no-such-head",
                    format!("fixture carries no {name} head"),
                    JsonObject::from([("head", JsonValue::from(name))]),
                )
            })
    };
    let c2 = tip_of("main")?;
    let side = tip_of("side")?;
    let c2_record = store.records.read(&RecordId::new(c2.clone())?)?;
    let c1 = c2_record
        .parents()
        .and_then(|parents| parents.first())
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            checkpoint_history::error::refusal(
                "conformance/no-parent",
                "main's tip carries no parent (expected c1)",
                JsonObject::new(),
            )
        })?
        .to_string();
    Ok((c1, c2, side))
}

pub(super) fn fork_point_c1_vs_c2_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let (c1, c2, _) = diff_fixture_ids(store)?;
    find_fork_point(&store.records, &c1, &c2, None)
}

pub(super) fn fork_point_main_vs_side_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let (_, c2, side) = diff_fixture_ids(store)?;
    find_fork_point(&store.records, &c2, &side, None)
}

/// `answers.diff_c1_to_c2_{files,hunks}`:
/// `diffCheckpoints({from: c1Id, to: c2Id, detail})` — full-id refs derived
/// from the committed store exactly like the generator's.
pub(super) fn diff_c1_to_c2(store: &StoreReader, detail: Detail) -> Result<JsonValue, Error> {
    let (c1, c2, _) = diff_fixture_ids(store)?;
    let options = DiffOptions {
        detail,
        ..DiffOptions::default()
    };
    diff_checkpoints(store, Some(&c1), &c2, &options)
}

// ---- show ----------------------------------------------------------------------

/// `planRestore`'s wire shape (the history crate keeps the plan typed; the
/// serialization boundary is the show answer's).
pub(super) fn plan_restore_json(plan: &PlanRestore) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        (
            "apply",
            JsonValue::Array(
                plan.apply
                    .iter()
                    .map(|apply| {
                        JsonValue::Object(JsonObject::from([
                            ("lane", JsonValue::from(apply.lane.as_str())),
                            ("entry", apply.entry.clone()),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "excluded",
            JsonValue::Array(
                plan.excluded
                    .iter()
                    .map(|excluded| {
                        JsonValue::Object(JsonObject::from([
                            ("lane", JsonValue::from(excluded.lane.as_str())),
                            ("reason", JsonValue::from(excluded.reason.as_str())),
                            ("entry", excluded.entry.clone()),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "notices",
            JsonValue::Array(
                plan.notices
                    .iter()
                    .map(|notice| {
                        JsonValue::Object(JsonObject::from([
                            ("level", JsonValue::from(notice.level.as_str())),
                            ("code", JsonValue::from(notice.code)),
                            ("lane", JsonValue::from(notice.lane.as_str())),
                            ("message", JsonValue::from(notice.message.as_str())),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]))
}

/// `answers.show`: resolve + record + `planRestore`. `capture` told where a
/// checkpoint's sealed values came from: null wherever there were none.
pub(super) fn show_answer(
    store: &StoreReader,
    reference: Option<&str>,
) -> Result<JsonValue, Error> {
    let from = store.resolve(reference)?;
    let record = store.records.read(&RecordId::new(from.id.clone())?)?;
    let restore_plan = plan_restore(&record, &store.registry)?;
    Ok(JsonValue::Object(JsonObject::from([
        ("from", from.to_json()),
        ("record", JsonValue::Object(record.value().clone())),
        ("restore_plan", plan_restore_json(&restore_plan)),
        ("capture", JsonValue::Null),
    ])))
}

/// The generator's `rootRecordId`: the one record no parent points from.
pub(super) fn show_first_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let mut root: Option<String> = None;
    for id in store.records.list_ids()? {
        let record = store.records.read(&RecordId::new(id.clone())?)?;
        if record
            .parents()
            .map(|parents| parents.is_empty())
            .unwrap_or(true)
        {
            root = Some(id);
            break;
        }
    }
    let root = root.ok_or_else(|| {
        checkpoint_history::error::refusal(
            "conformance/no-root-record",
            "no parentless record in this store",
            JsonObject::new(),
        )
    })?;
    show_answer(store, Some(&root))
}

/// `answers.read_lane_future`: `store.readLane(null, "future")` — the tip's
/// carried-forward unknown lane refuses `lane/unknown` from the standard
/// registry.
pub(super) fn read_lane_future_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let from = store.resolve(None)?;
    let record = store.records.read(&RecordId::new(from.id.clone())?)?;
    read_manifest(&store.blobs, &store.registry, &record, "future")
}

// ---- writer journey (writer-basics) ------------------------------------
//
// The Rust half of the writer-basics fixture: drive `checkpoint-store`'s
// write path — disposable init (`init_store`), immutable object
// publication (`publish_bytes`), lane-manifest publication and record mint
// (`save_prefix`, the save ordering law's prefix: manifests → record, no head
// movement, no journal) — over the SAME seeded logical inputs the original mint used,
// inside a throwaway store under `work`, then answer from what was written.
//
// ENTROPY NOTE: `init_store` mints its own KDF salt; the corpus pins the original
// salt in constants.kdf_salt_b64 precisely so this arm can substitute it and
// compare stamps. The substitution is asserted, never silent: every arm below
// first verifies that init stamped ITS OWN config honestly before comparing
// anything against the expected doc.
