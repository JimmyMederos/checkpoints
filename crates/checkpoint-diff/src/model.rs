//! Internal wire model shared by checkpoint, fork, and tree diff forms.

use std::collections::HashMap;

use checkpoint_format::value::{JsonObject, JsonValue};

use crate::config::{HUNKS_DROPPED_BY_BUDGET, HUNKS_NO_CONTENT_CHANGE};

/// One `hunksFor` result (diff-verb.mjs:746-791): every failure to read is its
/// own verdict.
#[derive(Debug, Clone)]
pub(crate) struct Envelope {
    pub(crate) hunks: Vec<JsonValue>,
    pub(crate) state: &'static str,
    pub(crate) more_changes: Option<i64>,
    pub(crate) detail: Option<String>,
    /// CARRIED FROM THE CLASSIFIER, never re-derived from the state
    /// (diff-verb.mjs:784-788): a file never classified answers null.
    pub(crate) content: Option<&'static str>,
    pub(crate) final_newline: Option<(bool, bool)>,
}

// Manifest model
// ---------------------------------------------------------------------------

/// One side of one row: the manifest's own facts about a path at one end.
/// `Absent` renders as `null`, never `{}` (`sideFromEntry`,
/// diff-verb.mjs:682-689).
/// Which side of reality a descriptor describes (`sideFromEntry`'s
/// `source:"manifest"` vs the tree form's `source:"tree"`,
/// diff-verb.mjs:685/:719).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SideSource {
    Manifest,
    Tree,
}

impl SideSource {
    fn as_str(self) -> &'static str {
        match self {
            SideSource::Manifest => "manifest",
            SideSource::Tree => "tree",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum SideEntry {
    Absent,
    Present {
        kind: String,
        size: Option<i64>,
        hash: Option<String>,
        mode: Option<i64>,
        target: Option<String>,
        /// The checkpoint pair/fork forms only ever describe manifests; the
        /// tree form constructs its sides with [`SideSource::Tree`].
        source: SideSource,
        /// JS tree-side race fact (:733): a path that vanished between plan
        /// and read is described as UNREADABLE with its code — never absent.
        /// Manifest sides never carry it. Wire shape: separate key, not a
        /// hash marker ("absent is not unreadable" law).
        unreadable: Option<String>,
    },
}

impl SideEntry {
    fn to_json(&self) -> JsonValue {
        match self {
            SideEntry::Absent => JsonValue::Null,
            SideEntry::Present {
                kind,
                size,
                hash,
                mode,
                target,
                source,
                unreadable,
            } => {
                // Key order: kind, size, hash, source, [mode], [target].
                let mut side = JsonObject::new();
                side.set("kind", JsonValue::from(kind.as_str()));
                side.set("size", size.map(JsonValue::Int).unwrap_or(JsonValue::Null));
                side.set(
                    "hash",
                    hash.as_deref()
                        .map(JsonValue::from)
                        .unwrap_or(JsonValue::Null),
                );
                side.set("source", JsonValue::from(source.as_str()));
                // JS tree-side race fact (:733): a separate `unreadable` key
                // on an otherwise-null side. Manifest sides never carry it.
                if source == &SideSource::Tree {
                    if let Some(code) = unreadable {
                        side.set("unreadable", JsonValue::from(code.as_str()));
                    }
                }
                if let Some(mode) = mode {
                    side.set("mode", JsonValue::Int(*mode));
                }
                if kind == "link" {
                    side.set(
                        "target",
                        target
                            .as_deref()
                            .map(JsonValue::from)
                            .unwrap_or(JsonValue::Null),
                    );
                }
                JsonValue::Object(side)
            }
        }
    }

    pub(crate) fn kind_str(&self) -> Option<&str> {
        match self {
            SideEntry::Present { kind, .. } => Some(kind.as_str()),
            SideEntry::Absent => None,
        }
    }

    pub(crate) fn hash_str(&self) -> Option<&str> {
        match self {
            SideEntry::Present { hash, .. } => hash.as_deref(),
            SideEntry::Absent => None,
        }
    }

    pub(crate) fn target_str(&self) -> Option<&str> {
        match self {
            SideEntry::Present { target, .. } => target.as_deref(),
            SideEntry::Absent => None,
        }
    }

    pub(crate) fn mode_int(&self) -> Option<i64> {
        match self {
            SideEntry::Present { mode, .. } => *mode,
            SideEntry::Absent => None,
        }
    }

    /// A link side diffs as its target text + "\n" (diff-verb.mjs:750, :761).
    pub(crate) fn link_bytes(&self) -> Option<Vec<u8>> {
        match self {
            SideEntry::Present { kind, target, .. } if kind == "link" => {
                Some(format!("{}\n", target.as_deref().unwrap_or("")).into_bytes())
            }
            _ => None,
        }
    }

    /// Did both lines end up with the same thing? Two deletions count as yes
    /// (`sameOutcome`, diff-verb.mjs:662-667).
    pub(crate) fn same_outcome(a: &SideEntry, b: &SideEntry) -> bool {
        match (a, b) {
            (SideEntry::Absent, SideEntry::Absent) => true,
            (SideEntry::Absent, _) | (_, SideEntry::Absent) => false,
            _ => {
                a.kind_str() == b.kind_str()
                    && a.hash_str() == b.hash_str()
                    && a.target_str() == b.target_str()
                    && a.mode_int() == b.mode_int()
            }
        }
    }
}

/// A manifest payload's entries keyed by path, PRESERVING the entries array
/// order (`manifestMap` + JS Map iteration order, diff-verb.mjs:477-480):
/// rows are emitted in before-side order first, then after-only additions.
pub(crate) struct ManifestMap<'a> {
    pub(crate) order: Vec<String>,
    pub(crate) entries: HashMap<String, &'a JsonObject>,
}

impl<'a> ManifestMap<'a> {
    pub(crate) fn new(payload: &'a JsonValue) -> Self {
        let mut map = ManifestMap {
            order: Vec::new(),
            entries: HashMap::new(),
        };
        if let Some(list) = payload
            .as_object()
            .and_then(|object| object.get("entries"))
            .and_then(JsonValue::as_array)
        {
            for entry in list {
                let Some(object) = entry.as_object() else {
                    continue;
                };
                let Some(path) = object.get("path").and_then(JsonValue::as_str) else {
                    continue;
                };
                if !map.entries.contains_key(path) {
                    map.order.push(path.to_string());
                    map.entries.insert(path.to_string(), object);
                }
            }
        }
        map
    }

    pub(crate) fn get(&self, path: &str) -> Option<&'a JsonObject> {
        self.entries.get(path).copied()
    }

    pub(crate) fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }
}

pub(crate) fn entry_side(entry: &JsonObject) -> SideEntry {
    let field_str = |key: &str| entry.get(key).and_then(JsonValue::as_str);
    SideEntry::Present {
        kind: field_str("kind").unwrap_or_default().to_string(),
        size: entry.get("size").and_then(JsonValue::as_int),
        hash: field_str("hash").map(str::to_string),
        // Number.isInteger(entry.mode) gates the mode field entirely
        // (diff-verb.mjs:686); JsonValue has no float variant so as_int IS
        // that gate.
        mode: entry.get("mode").and_then(JsonValue::as_int),
        target: field_str("target").map(str::to_string),
        // JS manifest sides never carry the tree race fact (:733).
        unreadable: None,
        source: SideSource::Manifest,
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// Where a row's hunk envelope lives: the row itself (two-way) or each changed
/// side (fork). Mirrors `hunkHolders` (diff-verb.mjs:332-334).
#[derive(Debug, Clone)]
pub(crate) enum HolderKind {
    Row,
    ForkSide { status: String },
}

/// One hunk envelope holder. `extra` records whether the appended keys
/// (`hunks_detail`, `content`, `final_newline`) exist yet — a holder never
/// assigned by [`hunks_for`] (files detail, mode-only) carries none of them,
/// which is a different wire fact from carrying nulls (the JS appends keys
/// only where `Object.assign` ran).
#[derive(Debug, Clone)]
pub(crate) struct Holder {
    pub(crate) kind: HolderKind,
    pub(crate) to: SideEntry,
    pub(crate) hunks: Vec<JsonValue>,
    pub(crate) hunks_state: Option<String>,
    pub(crate) more_changes: Option<i64>,
    pub(crate) extra: Option<ExtraFields>,
}

#[derive(Debug, Clone)]
pub(crate) struct ExtraFields {
    pub(crate) hunks_detail: Option<String>,
    pub(crate) content: Option<String>,
    pub(crate) final_newline: Option<(bool, bool)>,
}

impl Holder {
    pub(crate) fn new_row(to: SideEntry) -> Holder {
        Holder {
            kind: HolderKind::Row,
            to,
            hunks: Vec::new(),
            hunks_state: None,
            more_changes: None,
            extra: None,
        }
    }

    pub(crate) fn new_fork_side(status: &str, to: SideEntry) -> Holder {
        Holder {
            kind: HolderKind::ForkSide {
                status: status.to_string(),
            },
            to,
            hunks: Vec::new(),
            hunks_state: None,
            more_changes: None,
            extra: None,
        }
    }

    pub(crate) fn status_kind(&self) -> Option<&str> {
        match &self.kind {
            HolderKind::Row => None,
            HolderKind::ForkSide { status } => Some(status.as_str()),
        }
    }

    /// `Object.assign(holder, hunksFor-result)` — existing keys replaced IN
    /// PLACE, new keys appended in the literal's order (diff-verb.mjs:779-790).
    /// Shared with the tree form's hunk pipeline.
    pub(crate) fn assign_envelope(&mut self, env: Envelope) {
        self.hunks = env.hunks;
        self.hunks_state = Some(env.state.to_string());
        self.more_changes = env.more_changes;
        self.extra = Some(ExtraFields {
            hunks_detail: env.detail,
            content: env.content.map(str::to_string),
            final_newline: env.final_newline,
        });
    }

    /// The identical-change copy path: five fields, NO final_newline — exactly
    /// what `structuredClone(first)` carries (diff-verb.mjs:287-292).
    pub(crate) fn assign_cloned(&mut self, first: &Envelope) {
        self.hunks = first.hunks.clone();
        self.hunks_state = Some(first.state.to_string());
        self.more_changes = first.more_changes;
        self.extra = Some(ExtraFields {
            hunks_detail: first.detail.clone(),
            content: first.content.map(str::to_string),
            final_newline: None,
        });
    }

    /// Set the mode-only verdict: equal content by definition — there is
    /// nothing to show and saying "no hunks" about it would read as a failure
    /// to look (diff-verb.mjs:274-280). Shared with the tree form.
    pub(crate) fn set_mode_only(&mut self) {
        self.hunks = Vec::new();
        self.hunks_state = Some(HUNKS_NO_CONTENT_CHANGE.to_string());
    }

    fn carries_hunks(&self) -> bool {
        !self.hunks.is_empty()
    }

    /// Strip to the budget's empty shape, SAYING WHY. Extra keys survive the
    /// spread, exactly as the JS `{...holder, ...empty}` does
    /// (diff-verb.mjs:985-993).
    fn strip(&mut self) {
        self.hunks = Vec::new();
        self.hunks_state = Some(HUNKS_DROPPED_BY_BUDGET.to_string());
        self.more_changes = None;
    }

    /// Render this holder's envelope fields into `object`, which already holds
    /// the identity keys. Key order follows construction order everywhere.
    fn render_into(&self, object: &mut JsonObject) {
        object.set("hunks", JsonValue::Array(self.hunks.clone()));
        object.set(
            "hunks_state",
            self.hunks_state
                .as_deref()
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null),
        );
        object.set(
            "more_changes",
            self.more_changes
                .map(JsonValue::Int)
                .unwrap_or(JsonValue::Null),
        );
        if let Some(extra) = &self.extra {
            object.set(
                "hunks_detail",
                extra
                    .hunks_detail
                    .as_deref()
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
            );
            object.set(
                "content",
                extra
                    .content
                    .as_deref()
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
            );
            if let Some((from, to)) = extra.final_newline {
                let mut flag = JsonObject::new();
                flag.set("from", JsonValue::Bool(from));
                flag.set("to", JsonValue::Bool(to));
                object.set("final_newline", JsonValue::Object(flag));
            }
        }
    }
}

/// One row, either shape (two-way `manifestRow` diff-verb.mjs:670-680; fork
/// row diff-verb.mjs:579-587).
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub(crate) path: String,
    pub(crate) body: RowBody,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // wire-shape parity beats boxing the hot path
pub(crate) enum RowBody {
    TwoWay {
        status: String,
        from: SideEntry,
        holder: Holder,
    },
    Fork {
        diverged: bool,
        changed_on: Vec<&'static str>,
        identical_change: Option<bool>,
        base: SideEntry,
        a: Option<Holder>,
        b: Option<Holder>,
    },
}

impl Row {
    pub(crate) fn status(&self) -> Option<&str> {
        match &self.body {
            RowBody::TwoWay { status, .. } => Some(status.as_str()),
            RowBody::Fork { .. } => None,
        }
    }

    /// `(status, from, to)` for a two-way row.
    pub(crate) fn two_way_parts(&self) -> Option<(&str, &SideEntry, &SideEntry)> {
        match &self.body {
            RowBody::TwoWay {
                status,
                from,
                holder,
            } => Some((status.as_str(), from, &holder.to)),
            RowBody::Fork { .. } => None,
        }
    }

    /// `(diverged, changed_on, base)` for a fork row.
    pub(crate) fn fork_parts(&self) -> Option<(bool, &[&'static str], &SideEntry)> {
        match &self.body {
            RowBody::Fork {
                diverged,
                changed_on,
                base,
                ..
            } => Some((*diverged, changed_on, base)),
            RowBody::TwoWay { .. } => None,
        }
    }

    pub(crate) fn holders_mut(&mut self) -> Vec<&mut Holder> {
        match &mut self.body {
            RowBody::TwoWay { holder, .. } => vec![holder],
            RowBody::Fork { a, b, .. } => {
                let mut out: Vec<&mut Holder> = Vec::new();
                if let Some(a) = a {
                    out.push(a);
                }
                if let Some(b) = b {
                    out.push(b);
                }
                out
            }
        }
    }

    /// Does this row hold any lines at all? Either shape, one answer
    /// (`carriesHunks`, diff-verb.mjs:973-975).
    pub(crate) fn carries_hunks(&self) -> bool {
        match &self.body {
            RowBody::TwoWay { holder, .. } => holder.carries_hunks(),
            RowBody::Fork { a, b, .. } => a
                .as_ref()
                .map(Holder::carries_hunks)
                .or_else(|| b.as_ref().map(Holder::carries_hunks))
                .unwrap_or(false),
        }
    }

    /// A fork row loses BOTH sides together. Dropping one side of a diverged
    /// file and keeping the other would render a conflict as a one-sided edit
    /// (`stripHunks`). MUTANT:fork-budget-drops-one-side-of-a-conflict
    pub(crate) fn strip_hunks(&mut self) {
        match &mut self.body {
            RowBody::TwoWay { holder, .. } => holder.strip(),
            RowBody::Fork { a, b, .. } => {
                if let Some(a) = a {
                    a.strip();
                }
                if let Some(b) = b {
                    b.strip();
                }
            }
        }
    }

    pub(crate) fn to_json(&self) -> JsonValue {
        // Key order: two-way {path,status,from,to,hunks,hunks_state,
        // more_changes[,hunks_detail,content,final_newline]}; fork
        // {path,diverged,changed_on,identical_change,base,a,b}.
        let mut object = JsonObject::new();
        object.set("path", JsonValue::from(self.path.as_str()));
        match &self.body {
            RowBody::TwoWay {
                status,
                from,
                holder,
            } => {
                object.set("status", JsonValue::from(status.as_str()));
                object.set("from", from.to_json());
                object.set("to", holder.to.to_json());
                holder.render_into(&mut object);
            }
            RowBody::Fork {
                diverged,
                changed_on,
                identical_change,
                base,
                a,
                b,
            } => {
                object.set("diverged", JsonValue::Bool(*diverged));
                object.set(
                    "changed_on",
                    JsonValue::Array(changed_on.iter().map(|s| JsonValue::from(*s)).collect()),
                );
                object.set(
                    "identical_change",
                    identical_change
                        .map(JsonValue::Bool)
                        .unwrap_or(JsonValue::Null),
                );
                object.set("base", base.to_json());
                for (key, holder) in [("a", a.as_ref()), ("b", b.as_ref())] {
                    let value = match holder {
                        None => JsonValue::Null,
                        Some(holder) => {
                            let mut side = JsonObject::new();
                            if let HolderKind::ForkSide { status } = &holder.kind {
                                side.set("status", JsonValue::from(status.as_str()));
                            }
                            side.set("to", holder.to.to_json());
                            holder.render_into(&mut side);
                            JsonValue::Object(side)
                        }
                    };
                    object.set(key, value);
                }
            }
        }
        JsonValue::Object(object)
    }
}

/// The tree form builds its rows through the same constructor — the row
/// shape (and its key order) is one fact, not two.
pub(crate) fn two_way_row(status: &str, path: &str, from: SideEntry, to: SideEntry) -> Row {
    Row {
        path: path.to_string(),
        body: RowBody::TwoWay {
            status: status.to_string(),
            from,
            holder: Holder::new_row(to),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{SideEntry, SideSource};

    #[test]
    fn same_outcome_treats_two_deletions_as_identical() {
        let present = |mode: Option<i64>| SideEntry::Present {
            kind: "file".to_string(),
            size: Some(10),
            hash: Some("deadbeef".to_string()),
            mode,
            target: None,
            source: SideSource::Manifest,
            unreadable: None,
        };
        assert!(SideEntry::same_outcome(
            &SideEntry::Absent,
            &SideEntry::Absent
        ));
        assert!(!SideEntry::same_outcome(&SideEntry::Absent, &present(None)));
        assert!(!SideEntry::same_outcome(&present(None), &SideEntry::Absent));
        assert!(SideEntry::same_outcome(
            &present(Some(0o644)),
            &present(Some(0o644))
        ));
        assert!(!SideEntry::same_outcome(
            &present(Some(0o644)),
            &present(Some(0o755))
        ));
    }
}

// ---------------------------------------------------------------------------
