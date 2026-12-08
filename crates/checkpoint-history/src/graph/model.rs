use std::collections::HashMap;

use checkpoint_format::{JsonObject, JsonValue};

use crate::error::Error;
use crate::js::{js_field, js_map_key, js_strict_eq, js_string, js_truthy};
use crate::text::{locale_compare_ascii, utf16_cmp};
use crate::window::AgeVerdict;

use super::NodeState;

/// A graph node, internal bookkeeping shape (see `emitNode` for the wire
/// shape — `children` is internal and does not ship).
#[derive(Debug, Clone)]
pub(super) struct Node {
    pub(super) id: JsonValue,
    pub(super) short_serial: JsonValue,
    pub(super) ts: JsonValue,
    pub(super) state: NodeState,
    pub(super) lanes: JsonValue,
    pub(super) parents: Vec<JsonValue>,
    pub(super) heads: Vec<JsonValue>,
    pub(super) promoted: bool,
    pub(super) children: Vec<JsonValue>,
    pub(super) line: JsonValue,
    pub(super) age: AgeVerdict,
    pub(super) fork_point: bool,
    pub(super) serial_ambiguous: bool,
}

impl Node {
    pub(super) fn pruned_placeholder(id: JsonValue) -> Self {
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

/// An insertion-ordered map from map keys to nodes (ECMAScript `Map` insertion
/// order, keyed by [`js_map_key`]). `nodes` itself IS the insertion order,
/// so no separate order bookkeeping is kept.
pub(super) struct NodeMap {
    index: HashMap<String, usize>,
    nodes: Vec<Node>,
}

impl NodeMap {
    pub(super) fn new() -> Self {
        NodeMap {
            index: HashMap::new(),
            nodes: Vec::new(),
        }
    }

    /// `nodes.get(id) ?? nodes.set(id, placeholder).get(id)`.
    pub(super) fn node_for(&mut self, id: &JsonValue) -> Result<&mut Node, Error> {
        let key = js_map_key(id)?;
        if let Some(&at) = self.index.get(&key) {
            return Ok(&mut self.nodes[at]);
        }
        self.index.insert(key.clone(), self.nodes.len());
        self.nodes.push(Node::pruned_placeholder(id.clone()));
        Ok(self.nodes.last_mut().expect("just pushed"))
    }

    pub(super) fn get(&self, id: &JsonValue) -> Result<Option<&Node>, Error> {
        Ok(self.index.get(&js_map_key(id)?).map(|&at| &self.nodes[at]))
    }

    pub(super) fn len(&self) -> usize {
        self.nodes.len()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter()
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Node> {
        self.nodes.iter_mut()
    }
}

/// `orderHeads`: the line that existed FIRST owns the history two lines
/// share — `created_at` collation, then name. (Both are `localeCompare`
/// comparisons, implemented as ICU-root-over-ASCII, which agrees with code-unit order for
/// well-formed ISO timestamps and hex ids, and differs — deliberately — for
/// mixed-case names.)
pub(super) fn order_heads(heads: &[JsonValue]) -> Vec<JsonValue> {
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
///
/// Two string stamps compare by UTF-16 and two integer stamps numerically,
/// as ECMAScript's `a.ts < b.ts ? 1 : -1` does. A pair JavaScript cannot
/// order (a string against a number, or two stamps of another type) made the
/// JS comparator answer -1 both ways, so its sort order was unspecified; here
/// integer stamps sort before string stamps, those before any other truthy
/// stamp, and two stamps of that last kind fall to the id tiebreak (#77).
pub(super) fn compare_nodes(a: &Node, b: &Node) -> std::cmp::Ordering {
    use std::cmp::Ordering::{Greater, Less};
    let a_ts = js_truthy(&a.ts);
    let b_ts = js_truthy(&b.ts);
    if a_ts && b_ts && !js_strict_eq(&a.ts, &b.ts) {
        match (&a.ts, &b.ts) {
            (JsonValue::Str(x), JsonValue::Str(y)) => {
                return if utf16_cmp(x, y) == Less {
                    Greater
                } else {
                    Less
                };
            }
            (JsonValue::Int(x), JsonValue::Int(y)) => {
                return if x < y { Greater } else { Less };
            }
            (x, y) if ts_rank(x) != ts_rank(y) => return ts_rank(x).cmp(&ts_rank(y)),
            _ => {}
        }
    }
    if a_ts != b_ts {
        return if a_ts { Less } else { Greater };
    }
    locale_compare_ascii(&js_string(&a.id), &js_string(&b.id))
}

/// The sort rank of a truthy `ts` whose pair JavaScript cannot order.
fn ts_rank(ts: &JsonValue) -> u8 {
    match ts {
        JsonValue::Int(_) => 0,
        JsonValue::Str(_) => 1,
        _ => 2,
    }
}

/// The wire shape of one node: `children` does not ship; empty
/// and false fields are omitted.
pub(super) fn emit_node(node: &Node) -> JsonValue {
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

/// A node the ladder may never drop, evaluated on the
/// EMITTED shape.
pub(super) fn is_protected(node: &JsonValue) -> bool {
    // MUTANT:graph-budget-protection
    let heads = js_field(node, "heads").and_then(JsonValue::as_array);
    (heads.is_some_and(|h| !h.is_empty()))
        || js_field(node, "promoted") == Some(&JsonValue::Bool(true))
        || js_field(node, "fork_point") == Some(&JsonValue::Bool(true))
        || js_field(node, "state") == Some(&JsonValue::from(NodeState::Pruned.as_str()))
        || js_field(node, "age") == Some(&JsonValue::from(AgeVerdict::Undated.as_str()))
}
