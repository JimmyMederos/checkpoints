use checkpoint_format::{JsonObject, JsonValue, RecordId};

use crate::error::{refusal, Error};
use crate::js::{first_parent_js, js_map_key, js_string, js_truthy};
use crate::records::{EntryState, RecordStoreReader};

use super::{ForkRelationship, FORK_WALK_LIMIT};

struct ForkWalker {
    cursor: JsonValue,
    seen: Vec<(String, i64)>, // js_map_key → depth, first-set wins
    depth: i64,
    done: bool,
}

impl ForkWalker {
    fn new(start: JsonValue) -> Result<Self, Error> {
        let key = js_map_key(&start)?;
        Ok(ForkWalker {
            cursor: start,
            seen: vec![(key, 0)],
            depth: 0,
            done: false,
        })
    }

    fn seen_get(&self, key: &str) -> Option<i64> {
        self.seen.iter().find(|(k, _)| k == key).map(|(_, d)| *d)
    }
}

/// Where two lines parted, walking both chains one step at a time
/// (`findForkPoint`). Returns the wire object
/// `{relationship, base, distance_a, distance_b, reads, complete, unreadable}`.
/// `complete` is false when either chain hit a record that is not in this
/// store — an incomplete walk never reports a confident `unrelated`.
pub(super) fn find_fork_point(
    records: &RecordStoreReader,
    a: &str,
    b: &str,
    limit: Option<u64>,
) -> Result<JsonValue, Error> {
    let limit = limit.unwrap_or(FORK_WALK_LIMIT);
    if a.is_empty() || b.is_empty() {
        return Err(refusal(
            "graph/bad-fork-input",
            "findForkPoint needs two checkpoint ids",
            JsonObject::from([("a", JsonValue::from(a)), ("b", JsonValue::from(b))]),
        ));
    }
    if a == b {
        return Ok(JsonValue::Object(JsonObject::from([
            (
                "relationship",
                JsonValue::from(ForkRelationship::Same.as_str()),
            ),
            ("base", JsonValue::from(a)),
            ("distance_a", JsonValue::Int(0)),
            ("distance_b", JsonValue::Int(0)),
            ("reads", JsonValue::Int(0)),
            ("complete", JsonValue::Bool(true)),
            ("unreadable", JsonValue::Array(vec![])),
        ])));
    }

    let mut walkers = [
        ForkWalker::new(JsonValue::from(a))?,
        ForkWalker::new(JsonValue::from(b))?,
    ];
    let mut unreadable: Vec<JsonValue> = Vec::new();
    let mut reads: u64 = 0;

    while !walkers[0].done || !walkers[1].done {
        for index in 0..2 {
            // MUTANT:fork-walk-is-not-interleaved
            if walkers[index].done {
                continue;
            }
            if reads >= limit {
                return Err(refusal(
                    "graph/fork-walk-limit",
                    format!(
                        "these two lines have not met within {limit} records, so the search stopped rather than reading the whole store"
                    ),
                    JsonObject::from([
                        ("a", JsonValue::from(a)),
                        ("b", JsonValue::from(b)),
                        ("reads", JsonValue::Int(reads as i64)),
                        ("limit", JsonValue::Int(limit as i64)),
                        (
                            "recover",
                            JsonValue::from(
                                "compare the two checkpoints directly instead — that form reads two manifests and no history",
                            ),
                        ),
                    ]),
                ));
            }
            let cursor = walkers[index].cursor.clone();
            let record = match records.read_value(&cursor) {
                Ok(record) => {
                    reads += 1;
                    record
                }
                Err(err) => {
                    // A record that is NOT THERE ends this chain and is
                    // named; every other failure propagates.
                    if matches!(&err, Error::Checkpoint(e) if e.code == "record/missing") {
                        unreadable.push(cursor); // MUTANT:fork-walk-swallows-a-missing-record
                        walkers[index].done = true;
                        continue;
                    }
                    return Err(err);
                }
            };
            // MUTANT:fork-walk-follows-every-parent
            let parent = record
                .parents()
                .and_then(|parents| parents.first().cloned())
                .unwrap_or(JsonValue::Null);
            if !js_truthy(&parent) {
                walkers[index].done = true;
                continue;
            }
            walkers[index].depth += 1;
            let key = js_map_key(&parent)?;
            if walkers[index].seen_get(&key).is_none() {
                walkers[index]
                    .seen
                    .push((key.clone(), walkers[index].depth));
            }
            walkers[index].cursor = parent.clone();
            let other = &walkers[1 - index];
            if let Some(distance_other) = other.seen_get(&key) {
                // MUTANT:fork-walk-never-meets
                let relationship = if js_strict_eq(&parent, &JsonValue::from(a)) {
                    ForkRelationship::Ancestor
                } else if js_strict_eq(&parent, &JsonValue::from(b)) {
                    ForkRelationship::Descendant
                } else {
                    ForkRelationship::Parted
                };
                let distance_self = walkers[index].seen_get(&key);
                let (distance_a, distance_b) = if index == 0 {
                    (distance_self, Some(distance_other))
                } else {
                    (Some(distance_other), distance_self)
                };
                let to_json = |d: Option<i64>| d.map(JsonValue::Int).unwrap_or(JsonValue::Null);
                return Ok(JsonValue::Object(JsonObject::from([
                    ("relationship", JsonValue::from(relationship.as_str())),
                    ("base", parent.clone()),
                    ("distance_a", to_json(distance_a)),
                    ("distance_b", to_json(distance_b)),
                    ("reads", JsonValue::Int(reads as i64)),
                    ("complete", JsonValue::Bool(unreadable.is_empty())),
                    ("unreadable", JsonValue::Array(unreadable.clone())),
                ])));
            }
        }
    }

    // BOTH CHAINS ENDED WITHOUT MEETING. Whether that means "unrelated" or
    // "I could not tell" is decided by WHY they ended, never by the fact.
    let complete = unreadable.is_empty();
    Ok(JsonValue::Object(JsonObject::from([
        (
            "relationship",
            JsonValue::from(
                if complete {
                    ForkRelationship::Unrelated // MUTANT:fork-cut-walk-claims-unrelated
                } else {
                    ForkRelationship::CannotTell
                }
                .as_str(),
            ),
        ),
        ("base", JsonValue::Null),
        ("distance_a", JsonValue::Null),
        ("distance_b", JsonValue::Null),
        ("reads", JsonValue::Int(reads as i64)),
        ("complete", JsonValue::Bool(complete)),
        ("unreadable", JsonValue::Array(unreadable)),
    ])))
}
