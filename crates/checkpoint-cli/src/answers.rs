//! Verb answer composers — ported from the conformance oracle's reproducers
//! (`checkpoint-conformance/src/answers.rs`), which are themselves the green
//! ports of `store.mjs`'s `listHeads`, `show` and the generator's answer
//! shapes. The CLI cannot depend on the conformance crate (it is a gate, not
//! a library), so the ports live here verbatim.
//!
//! `ids` and `reachability` have NO JS CLI counterpart — they expose the
//! lane C `records` and `reachability` answer shapes as diagnostics, with the
//! same wire form so a consumer can diff them against the corpus.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::error::Error;
use checkpoint_history::lanes::PlanRestore;
use checkpoint_history::records::EntryState;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{
    name_is_current, plan_restore, reachable_objects, read_manifest, CurrentHead, ReachableSet,
    Root, RootKind, WalkOutcome, WalkStores,
};

// ---- small JS-semantics helpers (verbatim from the oracle) -------------------

/// `js_field` for the plain-object case: `obj[key]`, undefined when absent or
/// the value is no object.
fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// JS truthiness (`Boolean(x)`).
fn truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Int(n) => *n != 0,
        JsonValue::Str(s) => !s.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// JS `===` for the values this gate compares (primitives compare by value;
/// arrays/objects are reference-distinct across parses, hence never equal).
fn strict_eq(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Null, JsonValue::Null) => true,
        (JsonValue::Bool(x), JsonValue::Bool(y)) => x == y,
        (JsonValue::Int(x), JsonValue::Int(y)) => x == y,
        (JsonValue::Str(x), JsonValue::Str(y)) => x == y,
        _ => false,
    }
}

/// UTF-16 code-unit order (the JS default string comparator).
fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `new Date(x).getTime()` for the strict ISO-8601 form the corpus pins
/// (`YYYY-MM-DDTHH:MM:SS.sssZ`). Anything else is NaN, which `JSON.stringify`
/// renders as `null` — the caller maps `None` to `JsonValue::Null`.
fn iso_ms(value: &JsonValue) -> Option<f64> {
    let text = value.as_str()?;
    // Strict subset: exactly the fixed-width shape the corpus mints.
    if text.len() != 24 || !text.ends_with('Z') {
        return None;
    }
    let bytes = text.as_bytes();
    if !(bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'.')
    {
        return None;
    }
    let take = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        if part.bytes().any(|b| !b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let year = take(0..4)?;
    let month = take(5..7)?;
    let day = take(8..10)?;
    let hour = take(11..13)?;
    let minute = take(14..16)?;
    let second = take(17..19)?;
    let millis = take(20..23)?;
    let days = days_since_epoch(year, month, day)?;
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) as f64 * 1000.0 + millis as f64)
}

/// Days since 1970-01-01 (proleptic Gregorian, the ECMA-262 calendar).
fn days_since_epoch(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's days-from-civil algorithm.
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year.rem_euclid(400);
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146097 + day_of_era - 719468)
}

// ---- ids (the `records` answer shape; no JS CLI counterpart) -----------------

/// Every record id, read; a torn record's refusal IS its row (`{id, error}`).
pub fn ids_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let mut rows = Vec::new();
    for id in store.records.list_ids()? {
        let row = match store.records.read(&RecordId::new(id.as_str())?) {
            Ok(record) => JsonValue::Object(record.value().clone()),
            Err(err) => {
                let mut info = JsonObject::from([
                    ("code", JsonValue::from(err.code_string())),
                    ("message", JsonValue::from(err.to_string())),
                ]);
                if let Error::Checkpoint(checkpoint) = &err {
                    info.set("detail", JsonValue::Object(checkpoint.detail.clone()));
                }
                JsonValue::Object(JsonObject::from([
                    ("id", JsonValue::from(id.as_str())),
                    ("error", JsonValue::Object(info)),
                ]))
            }
        };
        rows.push(row);
    }
    Ok(JsonValue::Array(rows))
}

/// `heads.current()` as the wire sees it: the name value, or `null` for an
/// absent file. A nameless file (JS `undefined`, key omitted downstream)
/// never occurs in the corpus; it is an internal error here rather than a
/// guessed answer.
fn current_json(store: &StoreReader) -> Result<JsonValue, Error> {
    match store.heads.current()? {
        CurrentHead::Absent => Ok(JsonValue::Null),
        CurrentHead::Name(value) => Ok(value),
        CurrentHead::NoName => Err(checkpoint_history::error::refusal(
            "cli/current-head-nameless",
            "current-head.json parsed but carried no name (JS undefined; the corpus never produces it)",
            JsonObject::new(),
        )),
    }
}

// ---- heads -------------------------------------------------------------------

/// `store.mjs:listHeads` over `headStorage` — one reachability walk per head,
/// the SAME walk the collector uses. An incomplete walk totals nothing.
pub fn list_heads_answer(store: &StoreReader, against: &str) -> Result<JsonValue, Error> {
    let heads = store.heads.list()?;
    let current = store.heads.current()?;
    let baseline = heads
        .iter()
        .find(|head| field(head, "name").and_then(JsonValue::as_str) == Some(against))
        .cloned();

    let walk_stores = WalkStores {
        records: &store.records,
        heads: &store.heads,
        journal: &store.journal,
        blobs: &store.blobs,
        registry: &store.registry,
        records_dir: store.paths.records_dir.clone(),
    };

    // One walk per head, in list order.
    let mut walks: Vec<WalkOutcome<ReachableSet>> = Vec::new();
    for head in &heads {
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let checkpoint_id = field(head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        walks.push(reachable_objects(
            &walk_stores,
            &[Root {
                kind: RootKind::Head,
                name: name.to_string(),
                checkpoint_id: checkpoint_id.to_string(),
            }],
        )?);
    }

    let object_keys = |set: &ReachableSet| -> Vec<String> {
        set.objects
            .iter()
            .map(|object| format!("{}:{}", object.kind.as_str(), object.id))
            .collect()
    };

    let mut rows = Vec::new();
    for (index, head) in heads.iter().enumerate() {
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let checkpoint_id = field(head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let (retained_bytes, exclusive_bytes, checkpoints) = match &walks[index] {
            WalkOutcome::CannotTell { .. } => (JsonValue::Null, JsonValue::Null, JsonValue::Null),
            WalkOutcome::Complete(mine) => {
                let mine_keys = object_keys(mine);
                let retained: u64 = mine.objects.iter().map(|object| object.bytes).sum();
                let mut exclusive: u64 = 0;
                for (key_at, object) in mine.objects.iter().enumerate() {
                    let shared = heads.iter().enumerate().any(|(other_at, _)| {
                        other_at != index
                            && match &walks[other_at] {
                                WalkOutcome::Complete(other) => {
                                    object_keys(other).contains(&mine_keys[key_at])
                                }
                                WalkOutcome::CannotTell { .. } => false,
                            }
                    });
                    if !shared {
                        exclusive += object.bytes;
                    }
                }
                (
                    JsonValue::Int(retained as i64),
                    JsonValue::Int(exclusive as i64),
                    JsonValue::Int(mine.records),
                )
            }
        };
        let tip = store
            .records
            .read_if_present(&RecordId::new(checkpoint_id.to_string())?)?;
        let (short_serial, ts) = match tip.state {
            EntryState::Present => {
                let record = tip.record.as_ref().expect("present entry");
                (
                    record
                        .value()
                        .get("short_serial")
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                    record.value().get("ts").cloned().unwrap_or(JsonValue::Null),
                )
            }
            EntryState::Pruned => (JsonValue::Null, JsonValue::Null),
        };
        let divergence = match &baseline {
            Some(base) if field(base, "name").and_then(JsonValue::as_str) != Some(name) => {
                let base_id = field(base, "checkpoint_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                store.divergence(checkpoint_id, base_id, None)?.to_json()
            }
            _ => JsonValue::Null,
        };
        rows.push(JsonValue::Object(JsonObject::from([
            ("retained_bytes", retained_bytes),
            ("exclusive_bytes", exclusive_bytes),
            ("checkpoints", checkpoints),
            ("name", JsonValue::from(name)),
            (
                "current",
                JsonValue::Bool(name_is_current(&JsonValue::from(name), &current)),
            ),
            (
                "promoted",
                JsonValue::Bool(field(head, "promoted").is_some_and(truthy)),
            ),
            (
                "forked_from",
                field(head, "forked_from")
                    .cloned()
                    .unwrap_or(JsonValue::Null),
            ),
            ("checkpoint_id", JsonValue::from(checkpoint_id)),
            ("short_serial", short_serial),
            ("tip_state", JsonValue::from(tip.state.as_str())),
            ("ts", ts),
            ("divergence", divergence),
        ])));
    }

    Ok(JsonValue::Object(JsonObject::from([
        ("heads", JsonValue::Array(rows)),
        ("current", current_json(store)?),
        ("against", JsonValue::from(against)),
    ])))
}

// ---- reachability (the `reachability` answer shape; no JS CLI counterpart) ---

/// The generator's `serializeMarked`: the engine's Map as a key-sorted array
/// of `{key, kind, id, bytes, roots}` with each object's root labels sorted.
/// Keys are `blob:<hex>`/`record:<hex>` and labels are ASCII on the corpus;
/// both sorts are UTF-16 code-unit order, which [`utf16_cmp`] reproduces.
fn serialize_marked(set: &ReachableSet) -> JsonValue {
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

fn cannot_tell_json(reason: &str, detail: &JsonObject) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("complete", JsonValue::Bool(false)),
        ("reason", JsonValue::from(reason)),
        ("detail", JsonValue::Object(detail.clone())),
    ]))
}

/// `{roots, reachable}` — roots with the RULED horizon wired in; an
/// incomplete root set skips the walk exactly as the generator does
/// (`{skipped: "root set incomplete"}`).
pub fn reachability_answer(store: &StoreReader, now: f64) -> Result<JsonValue, Error> {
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

// ---- show --------------------------------------------------------------------

/// `planRestore`'s wire shape (the history crate keeps the plan typed; the
/// serialization boundary is the show answer's).
fn plan_restore_json(plan: &PlanRestore) -> JsonValue {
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
/// intact. A record with no `env` entry answers `null`.
fn capture_provenance(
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

/// `store.mjs:show`: resolve + record + `planRestore` + `captureProvenance`.
pub fn show_answer(store: &StoreReader, reference: Option<&str>) -> Result<JsonValue, Error> {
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
