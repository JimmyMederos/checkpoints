//! The text of `ckpt heads`.
//!
//! Two things differ from the bare listing, and both are only a view (the
//! `--json` document and what `ckpt gc` retains are untouched):
//!
//! * safety heads (the ones ckpt makes before it overwrites something: the
//!   `pre-load-*`, `pre-take-*`, `pre-restore-*` kind and a reclaimed
//!   workspace's rescue) are left out, with a line saying how many; `--all`
//!   lists them. A head is a safety head only if it carries the `rescue`
//!   stamp ckpt wrote on it, never because of how its name looks, so a head a
//!   person named `pre-load-mine` is always shown;
//! * a workspace's head shows the workspace's name beside its `ws-...` id.

use std::collections::{HashMap, HashSet};

use checkpoint_format::JsonValue;
use checkpoint_workspace::registry::Registry;

use crate::render::heads_lines as plain_lines;
use crate::store::OpenedStore;

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// Names of the heads stamped as safety heads. A store whose heads cannot be
/// listed hides nothing.
fn safety_heads(opened: &OpenedStore) -> HashSet<String> {
    opened
        .store
        .heads
        .list()
        .unwrap_or_default()
        .iter()
        .filter(|head| field(head, "rescue") == Some(&JsonValue::Bool(true)))
        .filter_map(|head| field(head, "name").and_then(JsonValue::as_str))
        .map(str::to_string)
        .collect()
}

/// Head name -> workspace name, for a workspace's save head and its rescue.
fn workspace_names(opened: &OpenedStore) -> HashMap<String, String> {
    let mut names = HashMap::new();
    if let Ok(listing) = Registry::open(&opened.root).list() {
        for record in listing.records {
            if let Some(rescue) = &record.rescue_head {
                names.insert(rescue.clone(), record.name.clone());
            }
            names.insert(record.workspace_id.clone(), record.name);
        }
    }
    names
}

pub(crate) fn heads_lines(opened: &OpenedStore, listing: &JsonValue, all: bool) -> Vec<String> {
    let safety = safety_heads(opened);
    let aliases = workspace_names(opened);
    let mut hidden = 0usize;
    let mut shown = Vec::new();
    for head in field(listing, "heads")
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
    {
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        if !all && safety.contains(name) {
            hidden += 1;
            continue;
        }
        let mut row = head.as_object().cloned().unwrap_or_default();
        if let Some(alias) = aliases.get(name) {
            row.set("name", JsonValue::from(format!("{name} ({alias})")));
        }
        shown.push(JsonValue::Object(row));
    }
    let mut view = listing.as_object().cloned().unwrap_or_default();
    view.set("heads", JsonValue::Array(shown));
    let mut lines = plain_lines(&JsonValue::Object(view));
    if hidden > 0 {
        lines.push(if hidden == 1 {
            "1 safety head hidden (made before ckpt overwrote something; \
             `ckpt heads --all` lists it)"
                .to_string()
        } else {
            format!(
                "{hidden} safety heads hidden (made before ckpt overwrote something; \
                 `ckpt heads --all` lists them)"
            )
        });
    }
    lines
}
