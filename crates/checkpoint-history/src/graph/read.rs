use std::collections::HashMap;

use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{JsonObject, JsonValue, RecordId};

use crate::error::{refusal, Error};
use crate::heads::{name_is_current, CurrentHead, HeadStoreReader};
use crate::js::{js_default_sort, js_field, js_map_key, js_string, js_truthy};
use crate::records::RecordStoreReader;
use crate::text::{locale_compare_ascii, utf16_cmp};
use crate::window::{classify_age, AgeVerdict};

use super::budget::fit_to_budget;
use super::model::{compare_nodes, emit_node, order_heads, Node, NodeMap};
use super::{GraphDetail, NodeState};

/// The whole DAG, as data (`readGraph`). Read-only; takes no lock.
///
/// `now` is the injected clock in epoch milliseconds — a view with no clock
/// refuses (`graph/no-clock`) rather than reading one. `budget_bytes` is the
/// payload byte ceiling, reported not enforced. Returns the sealed payload
/// as a JSON value whose key order and byte length match the JS
/// `JSON.stringify` of the same call.
pub(super) fn read_graph(
    records: &RecordStoreReader,
    heads: &HeadStoreReader,
    now: f64,
    detail: &str,
    budget_bytes: u64,
) -> Result<JsonValue, Error> {
    let detail = GraphDetail::parse(detail)?;
    // A VIEW WITH NO CLOCK REFUSES. It does not read one.
    if !now.is_finite() {
        // MUTANT:graph-reads-the-wall-clock
        return Err(refusal(
            "graph/no-clock",
            "the graph ages every node and needs an injected clock; it does not read one",
            JsonObject::from([(
                "recover",
                JsonValue::from(
                    "pass `now` (epoch milliseconds) — the store injects it from the clock it was opened with",
                ),
            )]),
        ));
    }
    if budget_bytes == 0 {
        return Err(refusal(
            "graph/bad-budget",
            "budget_bytes must be a positive number of bytes",
            JsonObject::from([("budget_bytes", JsonValue::Int(0))]),
        ));
    }

    let ids = records.list_ids()?;
    // `readAll`, synchronously: a record enumerated and GONE by the read
    // answers pruned via the enumerated set; every other failure propagates.
    let mut read_records: HashMap<String, CheckpointRecord> = HashMap::new();
    for id in &ids {
        match records.read(&RecordId::new(id.as_str())?) {
            Ok(record) => {
                read_records.insert(id.clone(), record);
            }
            Err(err) => {
                // MUTANT:graph-read-swallows-unreadable
                if matches!(&err, Error::Checkpoint(e) if e.code == "record/missing") {
                    continue;
                }
                return Err(err);
            }
        }
    }
    let heads_list = heads.list()?;
    let current = heads.current()?;

    // ---- nodes -------------------------------------------------------------
    // Every enumerated record, plus a PRUNED placeholder for anything pointed
    // at that is not here.
    let mut nodes = NodeMap::new();
    for id in &ids {
        let Some(record) = read_records.get(id) else {
            continue; // collected between the enumeration and the read
        };
        let node = nodes.node_for(&JsonValue::from(id.as_str()))?;
        node.state = NodeState::Present;
        node.short_serial = record
            .value()
            .get("short_serial")
            .cloned()
            .unwrap_or(JsonValue::Null);
        node.ts = record.value().get("ts").cloned().unwrap_or(JsonValue::Null);
        let mut lane_keys = record
            .value()
            .get("lanes")
            .map(crate::js::js_object_keys)
            .unwrap_or_default();
        lane_keys.sort_by(|a, b| utf16_cmp(a, b));
        node.lanes = JsonValue::Array(
            lane_keys
                .iter()
                .map(|k| JsonValue::from(k.as_str()))
                .collect(),
        );
        node.parents = match record.value().get("parents") {
            Some(JsonValue::Array(parents)) => parents.clone(),
            _ => Vec::new(),
        };
    }

    // EVERY parent, not parents[0]. (Line assignment below still follows the
    // first parent, exactly as `log` does.)
    let snapshot: Vec<(JsonValue, Vec<JsonValue>)> = nodes
        .iter()
        .map(|node| (node.id.clone(), node.parents.clone()))
        .collect();
    for (child_id, parents) in snapshot {
        for parent in parents {
            nodes.node_for(&parent)?.children.push(child_id.clone());
        }
    }
    for node in nodes.iter_mut() {
        js_default_sort(&mut node.children);
    }

    for head in &heads_list {
        let checkpoint_id = js_field(head, "checkpoint_id")
            .cloned()
            .unwrap_or(JsonValue::Null);
        let node = nodes.node_for(&checkpoint_id)?;
        if let Some(name) = js_field(head, "name") {
            node.heads.push(name.clone());
        }
        if js_field(head, "promoted").is_some_and(js_truthy) {
            node.promoted = true;
        }
    }
    for node in nodes.iter_mut() {
        js_default_sort(&mut node.heads);
    }

    // ---- lines -------------------------------------------------------------
    // Each head walks back along first parents claiming UNCLAIMED nodes and
    // stops at the first already-claimed one — that node is where this line
    // parted from the other.
    let mut claimed_by: HashMap<String, JsonValue> = HashMap::new();
    let mut lines: Vec<JsonObject> = Vec::new();
    for head in order_heads(&heads_list) {
        let name = js_field(&head, "name").cloned().unwrap_or(JsonValue::Null);
        let tip = js_field(&head, "checkpoint_id")
            .cloned()
            .unwrap_or(JsonValue::Null);
        let tip_node_state = nodes.get(&tip)?.map(|n| n.state);
        let tip_serial = nodes
            .get(&tip)?
            .map(|n| n.short_serial.clone())
            .unwrap_or(JsonValue::Null);
        let mut line = JsonObject::from([
            ("name", name.clone()),
            ("current", JsonValue::Bool(name_is_current(&name, &current))),
            (
                "promoted",
                JsonValue::Bool(js_field(&head, "promoted").is_some_and(js_truthy)),
            ),
            ("tip", tip.clone()),
            ("tip_serial", tip_serial),
            (
                "tip_state",
                JsonValue::from(tip_node_state.unwrap_or(NodeState::Pruned).as_str()),
            ),
            (
                "forked_from_head",
                js_field(&head, "forked_from")
                    .cloned()
                    .unwrap_or(JsonValue::Null),
            ),
            ("forked_at", JsonValue::Null),
            ("forked_from_line", JsonValue::Null),
            ("checkpoints", JsonValue::Int(0)),
            ("newest_ts", JsonValue::Null),
            ("oldest_ts", JsonValue::Null),
            ("stop_reason", JsonValue::from("root")),
        ]);
        let mut checkpoints: i64 = 0;
        let mut cursor = tip.clone();
        while js_truthy(&cursor) {
            let key = js_map_key(&cursor)?;
            if let Some(owner) = claimed_by.get(&key) {
                // WHERE THE LINES PARTED, named from the graph itself.
                line.set("forked_at", cursor.clone()); // MUTANT:graph-fork-point-not-recorded
                line.set("forked_from_line", owner.clone());
                line.set("stop_reason", JsonValue::from("fork"));
                break;
            }
            let Some(node) = nodes.get(&cursor)? else {
                break;
            };
            claimed_by.insert(key, name.clone());
            checkpoints += 1;
            if js_truthy(&node.ts) {
                let newest = line.get("newest_ts").expect("set above").clone();
                let oldest = line.get("oldest_ts").expect("set above").clone();
                if !js_truthy(&newest) || ts_greater_than(&node.ts, &newest) {
                    line.set("newest_ts", node.ts.clone());
                }
                if !js_truthy(&oldest) || ts_greater_than(&oldest, &node.ts) {
                    line.set("oldest_ts", node.ts.clone());
                }
            }
            if node.state == NodeState::Pruned {
                // The line does not END here, it stops being READABLE here.
                line.set("stop_reason", JsonValue::from("pruned")); // MUTANT:graph-pruned-line-reads-as-root
                break;
            }
            cursor = node.parents.first().cloned().unwrap_or(JsonValue::Null);
        }
        line.set("checkpoints", JsonValue::Int(checkpoints));
        lines.push(line);
    }

    for node in nodes.iter_mut() {
        node.line = claimed_by
            .get(&js_map_key(&node.id)?)
            .cloned()
            .unwrap_or(JsonValue::Null); // UNNAMED_LINE
    }

    // CHECKPOINTS NO HEAD REACHES — counted and TIPPED, and the count is only
    // a claim when the walk could finish.
    let unnamed_nodes: Vec<&Node> = nodes.iter().filter(|node| node.line.is_null()).collect();
    let cut_lines: Vec<JsonValue> = lines
        .iter()
        .filter(|line| line.get("stop_reason") == Some(&JsonValue::from("pruned")))
        .map(|line| line.get("name").cloned().unwrap_or(JsonValue::Null))
        .collect();
    let mut unnamed_tips: Vec<JsonValue> = unnamed_nodes
        .iter()
        .filter(|node| node.children.is_empty())
        .map(|node| node.id.clone())
        .collect();
    js_default_sort(&mut unnamed_tips);
    let unnamed = JsonObject::from([
        ("checkpoints", JsonValue::Int(unnamed_nodes.len() as i64)),
        ("tips", JsonValue::Array(unnamed_tips)),
        (
            "complete",
            JsonValue::Bool(cut_lines.is_empty()), // MUTANT:graph-unnamed-claims-unreachable-past-a-prune
        ),
        ("cut_by_pruned_lines", JsonValue::Array(cut_lines)),
    ]);

    // ---- ages, fork points, summary ---------------------------------------
    let mut age_counts: HashMap<AgeVerdict, i64> = HashMap::new();
    for node in nodes.iter_mut() {
        node.age = classify_age(Some(&node.ts), now, None); // MUTANT:graph-ages-nothing
        *age_counts.entry(node.age).or_insert(0) += 1;
        node.fork_point = node.children.len() > 1;
    }

    let mut fork_points: Vec<JsonValue> = Vec::new();
    for node in nodes.iter() {
        if !node.fork_point {
            continue;
        }
        fork_points.push(JsonValue::Object(JsonObject::from([
            ("id", node.id.clone()),
            ("short_serial", node.short_serial.clone()),
            ("ts", node.ts.clone()),
            ("line", node.line.clone()),
            ("children", JsonValue::Int(node.children.len() as i64)),
        ])));
    }
    fork_points.sort_by(|a, b| {
        locale_compare_ascii(
            &js_string(js_field(a, "id").unwrap_or(&JsonValue::Null)),
            &js_string(js_field(b, "id").unwrap_or(&JsonValue::Null)),
        )
    });

    // A STORED SERIAL IS ONLY UNIQUE AGAINST THE STORE THAT MINTED IT.
    // Prefix-sharing ids are CONTIGUOUS once sorted, so the two neighbours
    // decide it — no quadratic scan.
    let mut sorted_ids: Vec<JsonValue> = nodes.iter().map(|node| node.id.clone()).collect();
    js_default_sort(&mut sorted_ids);
    let mut position: HashMap<String, usize> = HashMap::new();
    for (index, id) in sorted_ids.iter().enumerate() {
        position.insert(js_map_key(id)?, index);
    }
    let mut ambiguous = 0i64;
    for node in nodes.iter_mut() {
        if !js_truthy(&node.short_serial) {
            continue;
        }
        let serial = js_string(&node.short_serial);
        let Some(&index) = position.get(&js_map_key(&node.id)?) else {
            continue;
        };
        let collides = [index.wrapping_sub(1), index + 1]
            .iter()
            .filter_map(|i| sorted_ids.get(*i))
            .any(|other| matches!(other, JsonValue::Str(o) if o.starts_with(&serial)));
        if collides {
            node.serial_ambiguous = true; // MUTANT:graph-ambiguous-serial-unreported
            ambiguous += 1;
        }
    }

    let mut rendered: Vec<&Node> = nodes.iter().collect();
    rendered.sort_by(|a, b| compare_nodes(a, b)); // MUTANT:graph-control-window-applied
    let rendered_nodes: Vec<JsonValue> = rendered.iter().map(|node| emit_node(node)).collect();

    // THE SUMMARY DESCRIBES THE STORE, NOT THE VIEW.
    let present = nodes
        .iter()
        .filter(|n| n.state == NodeState::Present)
        .count() as i64;
    let summary = JsonObject::from([
        ("checkpoints", JsonValue::Int(nodes.len() as i64)),
        ("present", JsonValue::Int(present)),
        ("pruned", JsonValue::Int(nodes.len() as i64 - present)),
        ("heads", JsonValue::Int(heads_list.len() as i64)),
        ("lines", JsonValue::Int(lines.len() as i64)),
        ("fork_points", JsonValue::Int(fork_points.len() as i64)),
        (
            "unnamed_checkpoints",
            unnamed
                .get("checkpoints")
                .cloned()
                .unwrap_or(JsonValue::Int(0)),
        ),
        ("ambiguous_serials", JsonValue::Int(ambiguous)),
        (
            "ages",
            JsonValue::Object(JsonObject::from([
                (
                    "within-window",
                    JsonValue::Int(*age_counts.get(&AgeVerdict::Within).unwrap_or(&0)),
                ),
                (
                    "older-than-window",
                    JsonValue::Int(*age_counts.get(&AgeVerdict::Older).unwrap_or(&0)),
                ),
                (
                    "undated",
                    JsonValue::Int(*age_counts.get(&AgeVerdict::Undated).unwrap_or(&0)),
                ),
            ])),
        ),
        ("reads", JsonValue::Int(read_records.len() as i64)),
    ]);

    let current_json = match &current {
        CurrentHead::Absent => Some(JsonValue::Null),
        CurrentHead::NoName => None, // JS `undefined`: the key is OMITTED
        CurrentHead::Name(name) => Some(name.clone()),
    };

    fit_to_budget(
        rendered_nodes,
        JsonValue::Array(lines.into_iter().map(JsonValue::Object).collect()),
        JsonValue::Array(fork_points),
        JsonValue::Object(unnamed),
        current_json,
        JsonValue::Object(summary),
        detail,
        budget_bytes,
    )
}

/// JS string `a > b` on timestamp fields: UTF-16 for two strings; two
/// numbers compare numerically; a mixed pair coerces to NaN and is false.
fn ts_greater_than(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Str(x), JsonValue::Str(y)) => utf16_cmp(x, y) == std::cmp::Ordering::Greater,
        (JsonValue::Int(x), JsonValue::Int(y)) => x > y,
        _ => false,
    }
}
