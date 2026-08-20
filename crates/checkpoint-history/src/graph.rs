//! The whole save-DAG in one pass — `graph.mjs` read side plus the
//! `budget.mjs` byte receipt.
//!
//! Ported behaviors:
//! - ONE enumeration of the records directory; every record read EXACTLY
//!   once (`readAll`). The JS runs this in a bounded-concurrency pool
//!   (`GRAPH_READ_CONCURRENCY = 32`); the Rust port is synchronous — the
//!   pool's Map insertion order is completion order in JS and masked by
//!   re-sorts at every consumer (ambiguity register #47), so the RESULTS and
//!   budget semantics are identical and the constant is kept as pinned.
//! - `record/missing` on the enumerate-then-read race answers `pruned` via
//!   the enumerated set; every other read failure propagates — never a
//!   quietly smaller graph.
//! - Line assignment: heads processed in `orderHeads` order (`created_at`
//!   collation, name tiebreak — the line that existed first owns the shared
//!   history); first-parent walks claim unclaimed nodes; `stop_reason` is
//!   `root` | `fork` | `pruned`; a line cut by a prune makes the unnamed
//!   count cannot-tell (`complete: false`), never a confident
//!   "reachable from no head".
//! - Ages: every node is LABELLED with the window's `classifyAge` verdict;
//!   the hide window never cuts this view.
//! - The budget ladder (`fitToBudget` + `sealBudget`): floor always
//!   rendered, rows dropped oldest-first, refilled newest-first, corrective
//!   pass capped at 8; protected rows (line tips, fork points, headed or
//!   promoted nodes, pruned, undated) are never dropped; `actual_bytes` is
//!   the exact `JSON.stringify` length of the returned payload, by fixed
//!   point; an impossible budget reports `met: false`, never throws.
//! - `find_fork_point`: both chains walked ALTERNATELY (cost is the
//!   DISTANCE, not the history); six classifications; `FORK_WALK_LIMIT`
//!   refuses `graph/fork-walk-limit`; a chain cut by a missing record is
//!   `cannot-tell`, never `unrelated`.

use std::collections::HashMap;

use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{stringify_json, JsonObject, JsonValue, RecordId};

use crate::error::{refusal, Error};
use crate::heads::{name_is_current, CurrentHead, HeadStoreReader};
use crate::js::{
    first_parent_js, js_default_sort, js_field, js_map_key, js_strict_eq, js_string, js_truthy,
};
use crate::records::{EntryState, RecordStoreReader};
use crate::text::{locale_compare_ascii, utf16_cmp};
use crate::window::{classify_age, AgeVerdict};

/// Every node the store holds, with its own row. The zoom-IN picture.
/// The `detail` selector for `read_graph` — the zoom level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GraphDetail {
    /// Everything: nodes with serials, timestamps, lanes, parents.
    Full,
    /// Lines, fork points and counts only — the subway map. The zoom-OUT.
    Lines,
}

impl GraphDetail {
    /// The pinned wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            GraphDetail::Full => "full",
            GraphDetail::Lines => "lines",
        }
    }

    /// Every legal selector, in the order the `graph/bad-detail` refusal
    /// lists them (the joined "full, lines" text is pinned).
    pub const ALL: [GraphDetail; 2] = [GraphDetail::Full, GraphDetail::Lines];

    /// Parse the caller's selector; anything else refuses `graph/bad-detail`
    /// with the pinned message and allowed-list detail.
    pub fn parse(detail: &str) -> Result<GraphDetail, Error> {
        GraphDetail::ALL
            .iter()
            .copied()
            .find(|d| d.as_str() == detail)
            .ok_or_else(|| {
                refusal(
                    "graph/bad-detail",
                    format!(
                        "detail must be one of {}",
                        GraphDetail::ALL
                            .iter()
                            .map(|d| d.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    JsonObject::from([
                        ("detail", JsonValue::from(detail)),
                        (
                            "allowed",
                            JsonValue::Array(
                                GraphDetail::ALL
                                    .iter()
                                    .map(|d| JsonValue::from(d.as_str()))
                                    .collect(),
                            ),
                        ),
                    ]),
                )
            })
    }
}

/// Whether a node's record bytes are in this store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeState {
    /// A record whose bytes are here.
    Present,
    /// A record something points AT whose bytes are gone.
    Pruned,
}

impl NodeState {
    /// The pinned wire string (the `state` field of an emitted node).
    pub fn as_str(self) -> &'static str {
        match self {
            NodeState::Present => "present",
            NodeState::Pruned => "pruned",
        }
    }
}

/// The default byte budget (`DEFAULT_GRAPH_BUDGET_BYTES`).
pub const DEFAULT_GRAPH_BUDGET_BYTES: u64 = 64 * 1024;

/// The pinned JS read-pool bound. The Rust port is synchronous; the constant
/// is kept because it is INTERFACES-pinned and consumers may assert it.
pub const GRAPH_READ_CONCURRENCY: usize = 32;

/// Which rung of the budget ladder the payload came off. Reported, never
/// inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rung {
    /// Every node fit: the payload is complete.
    Full,
    /// Some nodes were dropped to meet the budget.
    Trimmed,
    /// Nodes dropped entirely: lines, fork points and counts only.
    Lines,
}

impl Rung {
    /// The pinned wire string (the `detail_applied` field).
    pub fn as_str(self) -> &'static str {
        match self {
            Rung::Full => "full",
            Rung::Trimmed => "trimmed",
            Rung::Lines => "lines",
        }
    }
}

/// A `findForkPoint` relationship classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForkRelationship {
    /// The two ids are the same checkpoint.
    Same,
    /// `a` is an ancestor of `b`.
    Ancestor,
    /// `a` is a descendant of `b`.
    Descendant,
    /// The lines share an ancestor below both tips.
    Parted,
    /// Both chains ended at roots without meeting.
    Unrelated,
    /// A chain was cut by a missing record — never reported as unrelated.
    CannotTell,
}

impl ForkRelationship {
    /// The pinned wire string (the `relationship` field).
    pub fn as_str(self) -> &'static str {
        match self {
            ForkRelationship::Same => "same",
            ForkRelationship::Ancestor => "ancestor",
            ForkRelationship::Descendant => "descendant",
            ForkRelationship::Parted => "parted",
            ForkRelationship::Unrelated => "unrelated",
            ForkRelationship::CannotTell => "cannot-tell",
        }
    }
}

/// How many records one fork-point search may read before it refuses.
pub const FORK_WALK_LIMIT: u64 = 50_000;

/// How many times the budget corrective pass may give a node back.
pub const CORRECTION_LIMIT: usize = 8;

// ---------------------------------------------------------------------------
// budget.mjs
// ---------------------------------------------------------------------------

/// The fixed point of "how many bytes is the thing that contains this
/// number" (`exactBytes`). Four rounds is a backstop; two settle every real
/// payload. The serializer's own refusals (depth/unsafe-integer — reachable
/// only on hand-built values) propagate.
fn exact_bytes(build: impl Fn(i64) -> JsonValue) -> Result<i64, Error> {
    let mut guess: i64 = 0;
    for _ in 0..4 {
        let size = stringify_json(&build(guess))?.len() as i64;
        if size == guess {
            return Ok(guess);
        }
        guess = size;
    }
    Ok(guess)
}

/// Stamp the exact byte length of the payload onto the payload
/// (`sealBudget`). `result.budget` must already exist with `actual_bytes`
/// and `met` present — their WIDTH is part of what is measured.
fn seal_budget(mut result: JsonObject, budget_bytes: u64) -> Result<JsonObject, Error> {
    let budget = result
        .get("budget")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    let actual = exact_bytes(|size| {
        let mut b = budget.clone();
        b.set("actual_bytes", JsonValue::Int(size));
        b.set(
            "met",
            JsonValue::Bool(size >= 0 && (size as u64) <= budget_bytes),
        );
        let mut r = result.clone();
        r.set("budget", JsonValue::Object(b));
        JsonValue::Object(r)
    })?;
    let mut budget = budget;
    budget.set("actual_bytes", JsonValue::Int(actual));
    budget.set(
        "met",
        JsonValue::Bool(actual >= 0 && (actual as u64) <= budget_bytes),
    );
    result.set("budget", JsonValue::Object(budget));
    Ok(result)
}

// ---------------------------------------------------------------------------
// readGraph
// ---------------------------------------------------------------------------

/// A graph node, internal bookkeeping shape (see `emitNode` for the wire
/// shape — `children` is internal and does not ship).
#[derive(Debug, Clone)]
struct Node {
    id: JsonValue,
    short_serial: JsonValue,
    ts: JsonValue,
    state: NodeState,
    lanes: JsonValue,
    parents: Vec<JsonValue>,
    heads: Vec<JsonValue>,
    promoted: bool,
    children: Vec<JsonValue>,
    line: JsonValue,
    age: AgeVerdict,
    fork_point: bool,
    serial_ambiguous: bool,
}

impl Node {
    fn pruned_placeholder(id: JsonValue) -> Self {
        Node {
            id,
            short_serial: JsonValue::Null,
            ts: JsonValue::Null,
            state: NodeState::Pruned,
            lanes: JsonValue::Null,
            parents: Vec::new(),
            heads: Vec::new(),
            promoted: false,
            children: Vec::new(),
            line: JsonValue::Null,
            age: AgeVerdict::Undated,
            fork_point: false,
            serial_ambiguous: false,
        }
    }
}

/// An insertion-ordered map from JS map keys to nodes (JS `Map` insertion
/// order, keyed by [`js_map_key`]). `nodes` itself IS the insertion order,
/// so no separate order bookkeeping is kept.
struct NodeMap {
    index: HashMap<String, usize>,
    nodes: Vec<Node>,
}

impl NodeMap {
    fn new() -> Self {
        NodeMap {
            index: HashMap::new(),
            nodes: Vec::new(),
        }
    }

    /// `nodes.get(id) ?? nodes.set(id, placeholder).get(id)` (`nodeFor`).
    fn node_for(&mut self, id: &JsonValue) -> Result<&mut Node, Error> {
        let key = js_map_key(id)?;
        if let Some(&at) = self.index.get(&key) {
            return Ok(&mut self.nodes[at]);
        }
        self.index.insert(key.clone(), self.nodes.len());
        self.nodes.push(Node::pruned_placeholder(id.clone()));
        Ok(self.nodes.last_mut().expect("just pushed"))
    }

    fn get(&self, id: &JsonValue) -> Result<Option<&Node>, Error> {
        Ok(self.index.get(&js_map_key(id)?).map(|&at| &self.nodes[at]))
    }

    fn len(&self) -> usize {
        self.nodes.len()
    }

    fn iter(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter()
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut Node> {
        self.nodes.iter_mut()
    }
}

/// `orderHeads`: the line that existed FIRST owns the history two lines
/// share — `created_at` collation, then name. (Both are `localeCompare` in
/// JS; ported as ICU-root-over-ASCII, which agrees with code-unit order for
/// well-formed ISO timestamps and hex ids, and differs — deliberately — for
/// mixed-case names.)
fn order_heads(heads: &[JsonValue]) -> Vec<JsonValue> {
    let mut ordered = heads.to_vec();
    ordered.sort_by(|a, b| {
        let born_a = js_field(a, "created_at")
            .filter(|v| !v.is_null())
            .map(js_string)
            .unwrap_or_default();
        let born_b = js_field(b, "created_at")
            .filter(|v| !v.is_null())
            .map(js_string)
            .unwrap_or_default();
        // MUTANT:graph-younger-line-steals-the-shared-history
        match locale_compare_ascii(&born_a, &born_b) {
            std::cmp::Ordering::Equal => {
                let name_a = js_field(a, "name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                let name_b = js_field(b, "name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                locale_compare_ascii(name_a, name_b)
            }
            order => order,
        }
    });
    ordered
}

/// `compareNodes`: newest first (ts desc), ts-less last, id tiebreak so the
/// order is total.
fn compare_nodes(a: &Node, b: &Node) -> std::cmp::Ordering {
    let a_ts = js_truthy(&a.ts);
    let b_ts = js_truthy(&b.ts);
    if a_ts && b_ts && !js_strict_eq(&a.ts, &b.ts) {
        // JS `a.ts < b.ts ? 1 : -1`. Strings compare UTF-16; two numbers
        // compare numerically; a MIXED pair coerces a non-numeric string to
        // NaN and the comparison is false (a first) — reproduced arm by arm.
        let a_before_b = match (&a.ts, &b.ts) {
            (JsonValue::Str(x), JsonValue::Str(y)) => utf16_cmp(x, y) == std::cmp::Ordering::Less,
            (JsonValue::Int(x), JsonValue::Int(y)) => x < y,
            _ => false,
        };
        return if a_before_b {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Less
        };
    }
    if a_ts != b_ts {
        return if a_ts {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        };
    }
    locale_compare_ascii(&js_string(&a.id), &js_string(&b.id))
}

/// The wire shape of one node (`emitNode`): `children` does not ship; empty
/// and false fields are omitted.
fn emit_node(node: &Node) -> JsonValue {
    let mut out = JsonObject::from([
        ("id", node.id.clone()),
        ("short_serial", node.short_serial.clone()),
        ("ts", node.ts.clone()),
        ("state", JsonValue::from(node.state.as_str())),
        ("line", node.line.clone()),
        ("age", JsonValue::from(node.age.as_str())),
        ("parents", JsonValue::Array(node.parents.clone())),
        ("lanes", node.lanes.clone()),
    ]);
    if !node.heads.is_empty() {
        out.set("heads", JsonValue::Array(node.heads.clone()));
    }
    if node.promoted {
        out.set("promoted", JsonValue::Bool(true));
    }
    if node.fork_point {
        out.set("fork_point", JsonValue::Bool(true));
    }
    if node.serial_ambiguous {
        out.set("serial_ambiguous", JsonValue::Bool(true));
    }
    JsonValue::Object(out)
}

/// A node the ladder may never drop (`isProtected`), evaluated on the
/// EMITTED shape exactly as the JS does.
fn is_protected(node: &JsonValue) -> bool {
    // MUTANT:graph-budget-protection
    let heads = js_field(node, "heads").and_then(JsonValue::as_array);
    (heads.is_some_and(|h| !h.is_empty()))
        || js_field(node, "promoted") == Some(&JsonValue::Bool(true))
        || js_field(node, "fork_point") == Some(&JsonValue::Bool(true))
        || js_field(node, "state") == Some(&JsonValue::from(NodeState::Pruned.as_str()))
        || js_field(node, "age") == Some(&JsonValue::from(AgeVerdict::Undated.as_str()))
}

/// The whole DAG, as data (`readGraph`). Read-only; takes no lock.
///
/// `now` is the injected clock in epoch milliseconds — a view with no clock
/// refuses (`graph/no-clock`) rather than reading one. `budget_bytes` is the
/// payload byte ceiling, reported not enforced. Returns the sealed payload
/// as a JSON value whose key order and byte length match the JS
/// `JSON.stringify` of the same call.
pub fn read_graph(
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

// ---------------------------------------------------------------------------
// fitToBudget — the ladder
// ---------------------------------------------------------------------------

/// Assemble the payload in the JS key order:
/// `{nodes, lines, fork_points, unnamed, current, summary}` (the `current`
/// key omitted when the JS value would be `undefined`), then
/// `detail_requested`, `detail_applied`, `budget`.
#[allow(clippy::too_many_arguments)]
fn assemble(
    nodes: Vec<JsonValue>,
    lines: &JsonValue,
    fork_points: &JsonValue,
    unnamed: &JsonValue,
    current: Option<&JsonValue>,
    summary: &JsonValue,
    total: usize,
    detail: GraphDetail,
    applied: Rung,
    budget_bytes: u64,
) -> JsonObject {
    let mut out = JsonObject::new();
    out.set("nodes", JsonValue::Array(nodes.clone()));
    out.set("lines", lines.clone());
    out.set("fork_points", fork_points.clone());
    out.set("unnamed", unnamed.clone());
    if let Some(current) = current {
        out.set("current", current.clone());
    }
    out.set("summary", summary.clone());
    out.set("detail_requested", JsonValue::from(detail.as_str()));
    out.set("detail_applied", JsonValue::from(applied.as_str()));
    out.set(
        "budget",
        JsonValue::Object(JsonObject::from([
            ("requested_bytes", JsonValue::Int(budget_bytes as i64)),
            ("actual_bytes", JsonValue::Int(0)),
            ("met", JsonValue::Bool(false)),
            ("nodes_total", JsonValue::Int(total as i64)),
            ("nodes_shown", JsonValue::Int(nodes.len() as i64)),
            (
                "nodes_dropped",
                JsonValue::Int(total as i64 - nodes.len() as i64),
            ),
        ])),
    );
    out
}

/// THE LADDER (`fitToBudget`): floor always rendered; rows dropped
/// oldest-first (the rendered array is newest-first, so the drop walks it
/// backward); dropped rows refilled newest-first; a corrective pass
/// reconciles the estimate with the exact receipt; the budget is REPORTED,
/// never enforced by throwing.
#[allow(clippy::too_many_arguments)]
fn fit_to_budget(
    nodes: Vec<JsonValue>,
    lines: JsonValue,
    fork_points: JsonValue,
    unnamed: JsonValue,
    current: Option<JsonValue>,
    summary: JsonValue,
    detail: GraphDetail,
    budget_bytes: u64,
) -> Result<JsonValue, Error> {
    let total = nodes.len();
    let assemble_with = |nodes: Vec<JsonValue>, applied: Rung| {
        assemble(
            nodes,
            &lines,
            &fork_points,
            &unnamed,
            current.as_ref(),
            &summary,
            total,
            detail,
            applied,
            budget_bytes,
        )
    };

    if detail == GraphDetail::Lines {
        return Ok(JsonValue::Object(seal_budget(
            assemble_with(Vec::new(), Rung::Lines),
            budget_bytes,
        )?));
    }

    // The SELECTION runs on estimates; the RECEIPT is measured exactly.
    let costs: Vec<i64> = nodes
        .iter()
        .map(|node| Ok(stringify_json(node)?.len() as i64 + 1))
        .collect::<Result<Vec<i64>, Error>>()?;
    let floor_bytes = match seal_budget(assemble_with(Vec::new(), Rung::Lines), budget_bytes)?
        .get("budget")
        .and_then(|b| js_field(b, "actual_bytes"))
        .and_then(JsonValue::as_int)
    {
        Some(bytes) => bytes,
        None => {
            return Err(refusal(
                "graph/bad-budget",
                "budget receipt missing actual_bytes",
                JsonObject::new(),
            ))
        }
    };
    let mut keep: Vec<bool> = nodes.iter().map(|_| true).collect();
    let mut size: i64 = floor_bytes + costs.iter().sum::<i64>();

    // Drop oldest-first.
    let budget = budget_bytes as i64;
    for index in (0..nodes.len()).rev() {
        if size <= budget {
            break;
        }
        if is_protected(&nodes[index]) {
            continue;
        }
        keep[index] = false;
        size -= costs[index];
    }
    // THE REFILL: a row may stay dropped only if it genuinely does not fit.
    for index in 0..nodes.len() {
        if keep[index] {
            continue;
        }
        if size + costs[index] > budget {
            continue; // MUTANT:graph-budget-never-refills
        }
        keep[index] = true;
        size += costs[index];
    }

    // THE CORRECTIVE PASS: the receipt must be CHECKABLE.
    let last_droppable = |keep: &[bool]| -> Option<usize> {
        (0..nodes.len())
            .rev()
            .find(|&index| keep[index] && !is_protected(&nodes[index]))
    };
    for _ in 0..CORRECTION_LIMIT {
        let kept: Vec<JsonValue> = nodes
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(n, _)| n.clone())
            .collect();
        let rung = if kept.len() == total {
            Rung::Full
        } else if kept.is_empty() {
            Rung::Lines
        } else {
            Rung::Trimmed
        };
        let sealed = seal_budget(assemble_with(kept, rung), budget_bytes)?;
        let met = sealed
            .get("budget")
            .and_then(|b| js_field(b, "met"))
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        if met {
            return Ok(JsonValue::Object(sealed));
        }
        match last_droppable(&keep) {
            Some(oldest) => keep[oldest] = false,
            // Only protected rows left: `met: false`, honestly.
            None => return Ok(JsonValue::Object(sealed)),
        }
    }
    let kept: Vec<JsonValue> = nodes
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(n, _)| n.clone())
        .collect();
    let rung = if kept.is_empty() {
        Rung::Lines
    } else {
        Rung::Trimmed
    };
    Ok(JsonValue::Object(seal_budget(
        assemble_with(kept, rung),
        budget_bytes,
    )?))
}

// ---------------------------------------------------------------------------
// findForkPoint
// ---------------------------------------------------------------------------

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
pub fn find_fork_point(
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

// ---------------------------------------------------------------------------
// divergence — ancestry walk over the record DAG (heads.mjs in JS, but it is
// not a head operation: it touches only records)
// ---------------------------------------------------------------------------

/// Default per-side walk bound (`divergence`'s `limit = 1000`).
pub const DIVERGENCE_LIMIT: usize = 1000;

/// Where two lines parted (`divergence`). `base` is the newest common
/// ancestor; `ahead`/`behind` count the records each side carries past it.
/// `complete: false` means a walk was cut by the limit or a prune — the
/// counts are provisional, never "definitively unrelated".
#[derive(Debug, Clone, PartialEq)]
pub struct Divergence {
    /// The meeting point as stored (a string id on every reachable path).
    pub base: Option<JsonValue>,
    pub ahead: usize,
    pub behind: usize,
    pub complete: bool,
}

impl Divergence {
    /// The JS wire shape `{base, ahead, behind, complete}`.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("base", self.base.clone().unwrap_or(JsonValue::Null)),
            ("ahead", JsonValue::Int(self.ahead as i64)),
            ("behind", JsonValue::Int(self.behind as i64)),
            ("complete", JsonValue::Bool(self.complete)),
        ]))
    }
}

/// `divergence(records, aId, bId, { limit = 1000 })` — see the struct docs.
pub fn divergence(
    records: &RecordStoreReader,
    a_id: &str,
    b_id: &str,
    limit: Option<usize>,
) -> Result<Divergence, Error> {
    let limit = limit.unwrap_or(DIVERGENCE_LIMIT);
    if a_id == b_id {
        return Ok(Divergence {
            base: Some(JsonValue::from(a_id)),
            ahead: 0,
            behind: 0,
            complete: true,
        });
    }

    // Walk one ancestry up to the limit; a prune or the limit caps the
    // claim the result may make.
    let walk = |start: &str| -> Result<(Vec<JsonValue>, bool), Error> {
        let mut chain = Vec::new();
        let mut complete = true;
        let mut cursor = Some(JsonValue::from(start));
        while let Some(ref current) = cursor {
            if !js_truthy(current) || chain.len() >= limit {
                break;
            }
            let id = RecordId::new(crate::js::checked_record_id(current)?)?;
            let entry = records.read_if_present(&id)?;
            chain.push(JsonValue::from(entry.id.as_str()));
            if entry.state == EntryState::Pruned {
                complete = false;
                break;
            }
            cursor = first_parent_js(entry.record.as_ref().expect("present entry").value());
        }
        // Stopping at the limit is NOT reaching the root: counts are
        // provisional and the caller must be told.
        if cursor.as_ref().is_some_and(js_truthy) {
            complete = false;
        }
        Ok((chain, complete))
    };

    let (a_chain, a_complete) = walk(a_id)?;
    let (b_chain, b_complete) = walk(b_id)?;
    // bIndex: first occurrence index per id (JS Map.set keeps the FIRST
    // insertion's position; duplicate ids in a chain keep their earliest
    // index — `bIndex.set` would overwrite. JS overwrites on duplicates:
    // `new Map(b.chain.map((id, index) => [id, index]))` keeps the LAST
    // value for a repeated key. Reproduce exactly.)
    let mut b_index: Vec<(String, usize)> = Vec::new(); // js_map_key → index
    for (index, id) in b_chain.iter().enumerate() {
        let key = js_map_key(id)?;
        match b_index.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = index, // last wins, like the JS Map
            None => b_index.push((key, index)),
        }
    }
    for (index, id) in a_chain.iter().enumerate() {
        let key = js_map_key(id)?;
        if let Some((_, hit)) = b_index.iter().find(|(k, _)| *k == key) {
            return Ok(Divergence {
                base: Some(id.clone()),
                ahead: index,
                behind: *hit,
                complete: a_complete && b_complete,
            });
        }
    }
    Ok(Divergence {
        base: None,
        ahead: a_chain.len(),
        behind: b_chain.len(),
        complete: a_complete && b_complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_ids_diverge_by_zero() {
        // The a===b fast path never touches the store.
        let dir = std::env::temp_dir().join(format!(
            "ckpt-graph-test-{}-{}",
            std::process::id(),
            "identical"
        ));
        let records = RecordStoreReader::new(&dir);
        let id = "a".repeat(64);
        let d = divergence(&records, &id, &id, None).unwrap();
        assert_eq!(d.base, Some(JsonValue::from(id.as_str())));
        assert_eq!((d.ahead, d.behind, d.complete), (0, 0, true));
    }
}
