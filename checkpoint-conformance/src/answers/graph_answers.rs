//! Reachability, diff, lane, and show answers.

use checkpoint_diff::{diff_checkpoints, Detail, DiffOptions};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::error::Error;
use checkpoint_history::lanes::PlanRestore;
use checkpoint_history::records::EntryState;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{find_fork_point, plan_restore, read_manifest, ReachableSet, WalkOutcome};

use super::semantics::{field, iso_ms, strict_eq, truthy, utf16_cmp};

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

/// `store.mjs:captureProvenance`, ported verbatim over the read-side
/// primitives. The answer derives from the self-verifying records
/// themselves, never from a side file — that property survives the port
/// intact. Only `full-lanes` carries an ENV lane, so the reuse machinery is
/// exercised there and only there; the rest answer `null` because the record
/// has no `env` entry.
pub(super) fn capture_provenance(
    store: &StoreReader,
    record: &checkpoint_format::records::CheckpointRecord,
) -> Result<JsonValue, Error> {
    let entry = record.lanes().and_then(|lanes| lanes.get("env")).cloned();
    let Some(entry) = entry else {
        return Ok(JsonValue::Null);
    };
    if !store.registry.has("env") {
        return Ok(JsonValue::Null);
    }

    // Display-only read: an unreadable manifest must NOT silence the check.
    let payload = read_manifest(&store.blobs, &store.registry, record, "env").ok();
    let capture_id = payload
        .as_ref()
        .and_then(|p| field(p, "capture_id"))
        .cloned()
        .unwrap_or(JsonValue::Null);
    let captured_at = payload
        .as_ref()
        .and_then(|p| field(p, "captured_at"))
        .cloned()
        .unwrap_or(JsonValue::Null);
    // `new Date(record.ts).getTime() - new Date(captured_at).getTime()`;
    // NaN anywhere renders as null downstream.
    let age_at_checkpoint_ms = if truthy(&captured_at) {
        match (
            iso_ms(record.value().get("ts").unwrap_or(&JsonValue::Null)),
            iso_ms(&captured_at),
        ) {
            (Some(at), Some(captured)) => JsonValue::Int((at - captured) as i64),
            _ => JsonValue::Null,
        }
    } else {
        JsonValue::Null
    };

    let mut notices: Vec<JsonValue> = Vec::new();
    if payload.is_none() {
        notices.push(JsonValue::Object(JsonObject::from([
            ("level", JsonValue::from("loud")),
            ("code", JsonValue::from("env/capture-unreadable")),
            (
                "message",
                JsonValue::from(
                    "this checkpoint's ENV manifest could not be read, so its capture identity is unknown. Reuse cannot be ruled out.",
                ),
            ),
        ])));
    }

    // The reuse evidence comes from the records: every one read through the
    // verifying read path. Two checkpoints carrying the SAME capture carry
    // the same manifest_hash.
    let entry_hash = field(&entry, "manifest_hash")
        .cloned()
        .unwrap_or(JsonValue::Null);
    let mut carriers: Vec<JsonObject> = Vec::new();
    let mut present: Vec<String> = Vec::new();
    let mut referenced: Vec<String> = Vec::new();
    let mut child_ts: Vec<(String, String)> = Vec::new(); // parent → earliest child ts
    let mut parents_by_id: Vec<(String, Vec<String>)> = Vec::new();
    for id in store.records.list_ids()? {
        let other = store.records.read_if_present(&RecordId::new(id.clone())?)?;
        if other.state != EntryState::Present {
            continue;
        }
        let other_record = other.record.as_ref().expect("present entry");
        present.push(id.clone());
        let parents: Vec<String> = other_record
            .parents()
            .map(|parents| {
                parents
                    .iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        parents_by_id.push((id.clone(), parents.clone()));
        let other_ts = other_record
            .value()
            .get("ts")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        for parent in &parents {
            if !referenced.contains(parent) {
                referenced.push(parent.clone());
            }
            let known = child_ts
                .iter()
                .find(|(p, _)| p == parent)
                .map(|(_, ts)| ts.clone());
            if known.as_deref().is_none_or(|known| other_ts < known) {
                child_ts.retain(|(p, _)| p != parent);
                child_ts.push((parent.clone(), other_ts.to_string()));
            }
        }
        if id == record.id().as_str() {
            continue;
        }
        let other_hash = other_record
            .lanes()
            .and_then(|lanes| lanes.get("env"))
            .and_then(|env| field(env, "manifest_hash"))
            .cloned()
            .unwrap_or(JsonValue::Null);
        if strict_eq(&other_hash, &entry_hash) {
            carriers.push(other_record.value().clone());
        }
    }

    let ancestor_of = |ancestor_id: &str, start_id: &str| -> bool {
        let mut seen: Vec<&str> = Vec::new();
        let mut queue: Vec<&str> = parents_by_id
            .iter()
            .find(|(id, _)| id == start_id)
            .map(|(_, parents)| parents.iter().map(String::as_str).collect())
            .unwrap_or_default();
        while let Some(current) = queue.first().copied() {
            queue.remove(0);
            if current == ancestor_id {
                return true;
            }
            if seen.contains(&current) {
                continue;
            }
            seen.push(current);
            if let Some((_, parents)) = parents_by_id.iter().find(|(id, _)| id == current) {
                queue.extend(parents.iter().map(String::as_str));
            }
        }
        false
    };

    // A reuse carried ONLY by a pruned checkpoint is undetectable — say so,
    // but ONLY where it could change the answer (a pruned record bounded by a
    // child older than the capture cannot have carried it).
    let captured_at_str = captured_at.as_str().unwrap_or("0000");
    let relevant_pruned: Vec<&String> = referenced
        .iter()
        .filter(|id| {
            !present.contains(id)
                && child_ts
                    .iter()
                    .find(|(p, _)| p == *id)
                    .map(|(_, ts)| ts.as_str())
                    .unwrap_or("9999")
                    > captured_at_str
        })
        .collect();
    let pruned_count = relevant_pruned.len();
    let evidence_complete = pruned_count == 0;
    if pruned_count > 0 {
        notices.push(JsonValue::Object(JsonObject::from([
            ("level", JsonValue::from("notice")),
            ("code", JsonValue::from("env/evidence-pruned")),
            (
                "message",
                JsonValue::from(format!(
                    "{pruned_count} pruned checkpoint{} could have carried this capture but cannot be examined. \"Not reused\" here means \"no reuse found among the records that still exist\".",
                    if pruned_count == 1 { "" } else { "s" }
                )),
            ),
        ])));
    }

    let record_ts = record
        .value()
        .get("ts")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let carrier_field = |carrier: &JsonObject, key: &str| -> JsonValue {
        carrier.get(key).cloned().unwrap_or(JsonValue::Null)
    };
    let mut earlier: Vec<&JsonObject> = carriers
        .iter()
        .filter(|carrier| carrier_field(carrier, "ts").as_str().unwrap_or("") < record_ts)
        .collect();
    earlier.sort_by(|a, b| {
        utf16_cmp(
            carrier_field(a, "ts").as_str().unwrap_or(""),
            carrier_field(b, "ts").as_str().unwrap_or(""),
        )
    });
    let tied: Vec<&JsonObject> = carriers
        .iter()
        .filter(|carrier| carrier_field(carrier, "ts").as_str().unwrap_or("") == record_ts)
        .collect();
    let carrier_id = |carrier: &JsonObject| -> String {
        carrier_field(carrier, "id")
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    let by_ancestry: Vec<&&JsonObject> = tied
        .iter()
        .filter(|carrier| ancestor_of(&carrier_id(carrier), record.id().as_str()))
        .collect();
    let ambiguous: Vec<&&JsonObject> = tied
        .iter()
        .filter(|carrier| {
            !ancestor_of(&carrier_id(carrier), record.id().as_str())
                && !ancestor_of(record.id().as_str(), &carrier_id(carrier))
        })
        .collect();
    let earlier = earlier
        .first()
        .copied()
        .or(by_ancestry.first().copied().copied());

    let mut reused_from = JsonValue::Null;
    let mut shared_with: Option<JsonValue> = None;
    if earlier.is_none() && !ambiguous.is_empty() {
        let serials: Vec<String> = ambiguous
            .iter()
            .map(|carrier| {
                carrier_field(carrier, "short_serial")
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        notices.push(JsonValue::Object(JsonObject::from([
            ("level", JsonValue::from("loud")),
            ("code", JsonValue::from("env/capture-shared-ambiguous-order")),
            (
                "message",
                JsonValue::from(format!(
                    "this checkpoint shares its ENV capture with {}, stamped at the same instant and on unrelated lines — the records cannot say which came first. One of them is a replay of the other.",
                    serials.join(", ")
                )),
            ),
        ])));
        shared_with = Some(JsonValue::Array(
            ambiguous
                .iter()
                .map(|carrier| {
                    JsonValue::Object(JsonObject::from([
                        ("id", carrier_field(carrier, "id")),
                        ("short_serial", carrier_field(carrier, "short_serial")),
                        ("ts", carrier_field(carrier, "ts")),
                    ]))
                })
                .collect(),
        ));
    }
    if let Some(earlier) = earlier {
        let reused = JsonValue::Object(JsonObject::from([
            ("id", carrier_field(earlier, "id")),
            ("short_serial", carrier_field(earlier, "short_serial")),
            ("ts", carrier_field(earlier, "ts")),
        ]));
        let serial = carrier_field(earlier, "short_serial")
            .as_str()
            .unwrap_or("")
            .to_string();
        reused_from = reused;
        notices.push(JsonValue::Object(JsonObject::from([
            ("level", JsonValue::from("loud")),
            ("code", JsonValue::from("env/capture-reused")),
            (
                "message",
                JsonValue::from(format!(
                    "this checkpoint's ENV lane REUSES the capture first carried by {serial} at {}. It is not a fresh reading of this machine's environment — any value rotated since then is the OLD one.",
                    captured_at.as_str().unwrap_or("null")
                )),
            ),
        ])));
    }

    let mut provenance = JsonObject::from([
        ("capture_id", capture_id),
        ("captured_at", captured_at),
        ("age_at_checkpoint_ms", age_at_checkpoint_ms),
        ("reused_from", reused_from),
        ("scope", JsonValue::from("store-wide")),
        ("evidence_complete", JsonValue::Bool(evidence_complete)),
        ("notices", JsonValue::Array(notices)),
    ]);
    // JS sets `shared_with` only in the ambiguous branch; the key is absent
    // otherwise (and canonicalize would refuse an undefined).
    if let Some(shared_with) = shared_with {
        provenance.set("shared_with", shared_with);
    }
    Ok(JsonValue::Object(provenance))
}

/// `answers.show` / `show_first`: resolve + record + `planRestore` +
/// `captureProvenance` (`store.mjs:show`).
pub(super) fn show_answer(
    store: &StoreReader,
    reference: Option<&str>,
) -> Result<JsonValue, Error> {
    let from = store.resolve(reference)?;
    let record = store.records.read(&RecordId::new(from.id.clone())?)?;
    let restore_plan = plan_restore(&record, &store.registry, None)?;
    let capture = capture_provenance(store, &record)?;
    Ok(JsonValue::Object(JsonObject::from([
        ("from", from.to_json()),
        ("record", JsonValue::Object(record.value().clone())),
        ("restore_plan", plan_restore_json(&restore_plan)),
        ("capture", capture),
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

// ---- Gate-2 writer journey (writer-basics) ------------------------------------
//
// The Rust half of the writer-basics fixture: drive `checkpoint-store`'s
// landed Gate-2 write path — disposable init (`init_store`), immutable object
// publication (`publish_bytes`), lane-manifest publication and record mint
// (`save_prefix`, the save ordering law's prefix: manifests → record, no head
// movement, no journal) — over the SAME seeded logical inputs the JS mint used,
// inside a throwaway store under `work`, then answer from what was written.
//
// ENTROPY NOTE: `init_store` mints its own KDF salt; the corpus pins the JS
// salt in constants.kdf_salt_b64 precisely so this arm can substitute it and
// compare stamps. The substitution is asserted, never silent: every arm below
// first verifies that init stamped ITS OWN config honestly before comparing
// anything against the expected doc.
