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

mod budget;
mod divergence;
mod fork;
mod model;
mod read;
#[cfg(test)]
mod tests;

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
    read::read_graph(records, heads, now, detail, budget_bytes)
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
    fork::find_fork_point(records, a, b, limit)
}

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
    divergence::divergence(records, a_id, b_id, limit)
}
