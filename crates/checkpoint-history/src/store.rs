//! `StoreReader` — the read-only composition over the store layout, wiring
//! the pieces together: `resolve`, `log`, `graph`,
//! `roots` (with the horizon wired in), `reachable`.
//!
//! Read-only nucleus: nothing here writes, nothing takes the lock.

use std::path::Path;

use checkpoint_format::heads::DEFAULT_HEAD;
use checkpoint_format::layout::{layout, StorePaths};
use checkpoint_format::{JsonObject, JsonValue};

use crate::error::{refusal, Error};
use crate::graph::read_graph;
use crate::graph::DIVERGENCE_LIMIT;
use crate::heads::HeadStoreReader;
use crate::horizon::{JournalHorizon, JOURNAL_HORIZON_MS};
use crate::journal::JournalReader;
use crate::js::{js_field, js_object_keys};
use crate::lanes::LaneRegistryReader;
use crate::reachability::{
    collect_roots, reachable_objects, CollectedRoots, ReachableSet, Root, WalkOutcome,
};
use crate::records::RecordStoreReader;
use crate::text::utf16_cmp;
use crate::window::apply_hide_window;
use checkpoint_cas::BlobReader;

/// The read-only store facade.
pub struct StoreReader {
    pub paths: StorePaths,
    pub records: RecordStoreReader,
    pub heads: HeadStoreReader,
    pub journal: JournalReader,
    pub blobs: BlobReader,
    pub registry: LaneRegistryReader,
    fs: crate::store_fs::StoreFs,
}

impl StoreReader {
    /// Open the store rooted at `root` for reading (no writes, no lock).
    pub fn new(root: impl AsRef<Path>) -> Self {
        let paths = layout(root);
        StoreReader {
            records: RecordStoreReader::new(&paths.records_dir),
            heads: HeadStoreReader::new(&paths.heads_dir, &paths.current_file),
            journal: JournalReader::new(&paths.root),
            blobs: BlobReader::new(&paths),
            registry: LaneRegistryReader::engine_lanes(),
            fs: crate::store_fs::StoreFs::open(&paths.root),
            paths,
        }
    }

    /// Open every read component from clones of one already-opened authority.
    /// This is the decide-check-write constructor: no component re-resolves
    /// the ambient store pathname while a destructive transaction is active.
    pub fn from_authority(
        root: impl AsRef<Path>,
        authority: &checkpoint_fs::PlatformRootedDir,
    ) -> Result<Self, checkpoint_format::CheckpointError> {
        let paths = layout(root);
        authority.assert_path_binding(&paths.root)?;
        Ok(StoreReader {
            records: RecordStoreReader::from_authority(authority)?,
            heads: HeadStoreReader::from_authority(authority, &paths.current_file)?,
            journal: JournalReader::from_authority(authority, &paths.root)?,
            blobs: BlobReader::from_authority(&paths, authority)?,
            registry: LaneRegistryReader::engine_lanes(),
            fs: crate::store_fs::StoreFs::from_authority(authority)?,
            paths,
        })
    }

    pub(crate) fn walk_stores(&self) -> crate::reachability::WalkStores<'_> {
        crate::reachability::WalkStores {
            records: &self.records,
            heads: &self.heads,
            journal: &self.journal,
            blobs: &self.blobs,
            registry: &self.registry,
            records_dir: self.paths.records_dir.clone(),
        }
    }

    /// `store.resolve(reference)`: a head name if one exists by that name,
    /// otherwise a checkpoint id/serial. Null/empty reference → the current
    /// head, falling back to the default head; a store with no such head
    /// refuses `store/empty`.
    pub fn resolve(&self, reference: Option<&str>) -> Result<Resolution, Error> {
        match reference {
            None | Some("") => {
                let current = match self.heads.current()? {
                    crate::heads::CurrentHead::Absent | crate::heads::CurrentHead::NoName => None,
                    crate::heads::CurrentHead::Name(value) => value.as_str().map(str::to_string),
                };
                let current = current.unwrap_or_else(|| DEFAULT_HEAD.to_string());
                if !self.heads.exists(&current)? {
                    return Err(refusal(
                        "store/empty",
                        "this store has no checkpoints yet",
                        JsonObject::from([("head", JsonValue::from(current.as_str()))]),
                    ));
                }
                let head = self.heads.read(&current)?;
                let id = js_field(&head, "checkpoint_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                Ok(Resolution {
                    kind: ResolutionKind::Head,
                    head: Some(current),
                    id,
                })
            }
            Some(reference) => {
                if self.heads.exists(reference)? {
                    let head = self.heads.read(reference)?;
                    let id = js_field(&head, "checkpoint_id")
                        .and_then(JsonValue::as_str)
                        .unwrap_or_default()
                        .to_string();
                    return Ok(Resolution {
                        kind: ResolutionKind::Head,
                        head: Some(reference.to_string()),
                        id,
                    });
                }
                Ok(Resolution {
                    kind: ResolutionKind::Checkpoint,
                    head: None,
                    id: self.records.resolve(reference)?.into_string(),
                })
            }
        }
    }

    /// `store.log(reference, { limit, all, now })`: one line's ancestry as a
    /// windowed history view. The window is applied to the WALK's rows after
    /// the limit cut; `complete`/`truncated`/`stop_reason` are computed from
    /// the walk, never from the windowed rows. A damaged record below the
    /// first row ends the list as its own `damaged` row: the newer
    /// checkpoints are intact, and what is beyond it cannot be followed.
    pub fn log(
        &self,
        reference: Option<&str>,
        limit: Option<i64>,
        all: bool,
        now: f64,
    ) -> Result<JsonValue, Error> {
        let limit = limit.unwrap_or(20);
        let from = self.resolve(reference)?;
        let (walk, damaged) = self
            .records
            .traverse_to_damage(&from.id, Some(limit.max(0) as usize))?;
        let damaged = match damaged {
            Some((_, error)) if walk.entries.is_empty() => return Err(error),
            other => other,
        };
        let mut walked: Vec<JsonValue> = Vec::new();
        for entry in &walk.entries {
            let row = match entry.state {
                crate::records::EntryState::Present => {
                    let record = entry.record.as_ref().expect("present entry");
                    let mut lane_keys = record
                        .value()
                        .get("lanes")
                        .map(js_object_keys)
                        .unwrap_or_default();
                    lane_keys.sort_by(|a, b| utf16_cmp(a, b));
                    let mut row = JsonObject::from([
                        ("state", JsonValue::from("present")),
                        ("id", JsonValue::from(entry.id.as_str())),
                        (
                            "short_serial",
                            record
                                .value()
                                .get("short_serial")
                                .cloned()
                                .unwrap_or(JsonValue::Null),
                        ),
                        (
                            "ts",
                            record.value().get("ts").cloned().unwrap_or(JsonValue::Null),
                        ),
                        (
                            "lanes",
                            JsonValue::Array(
                                lane_keys
                                    .iter()
                                    .map(|k| JsonValue::from(k.as_str()))
                                    .collect(),
                            ),
                        ),
                        (
                            "parents",
                            record
                                .value()
                                .get("parents")
                                .cloned()
                                .unwrap_or(JsonValue::Null),
                        ),
                    ]);
                    // A note given to `ckpt save -m`. Records without one add
                    // no key, so answers for older stores are unchanged.
                    if let Some(message) = record.value().get("message") {
                        row.set("message", message.clone());
                    }
                    JsonValue::Object(row)
                }
                crate::records::EntryState::Pruned => JsonValue::Object(JsonObject::from([
                    ("state", JsonValue::from("pruned")),
                    ("id", JsonValue::from(entry.id.as_str())),
                    ("short_serial", JsonValue::Null),
                    ("ts", JsonValue::Null),
                    ("lanes", JsonValue::Null),
                    ("parents", JsonValue::Null),
                ])),
            };
            walked.push(row);
        }
        if let Some((id, error)) = &damaged {
            walked.push(JsonValue::Object(JsonObject::from([
                ("state", JsonValue::from("damaged")),
                ("id", JsonValue::from(id.as_str())),
                ("short_serial", JsonValue::Null),
                ("ts", JsonValue::Null),
                ("lanes", JsonValue::Null),
                ("parents", JsonValue::Null),
                ("code", JsonValue::from(error.code_string())),
            ])));
        }
        let (rows, window) = apply_hide_window(&walked, now, all, None)?; // MUTANT:log-window-not-applied
        let pruned = walk
            .entries
            .iter()
            .any(|entry| entry.state == crate::records::EntryState::Pruned); // MUTANT:log-stop-reason-guesses-pruned
        Ok(JsonValue::Object(JsonObject::from([
            ("from", from.to_json()),
            ("complete", JsonValue::Bool(walk.complete)),
            ("truncated", JsonValue::Bool(walk.truncated)),
            (
                "stop_reason",
                JsonValue::from(if damaged.is_some() {
                    "damaged"
                } else if pruned {
                    "pruned"
                } else if walk.truncated {
                    "limit"
                } else {
                    "end"
                }),
            ),
            ("limit", JsonValue::Int(limit)),
            ("entries", JsonValue::Array(rows)),
            ("window", window.to_json()),
        ])))
    }

    /// `store.graph(...)` — the whole save-DAG. See [`read_graph`].
    pub fn graph(&self, now: f64, detail: &str, budget_bytes: u64) -> Result<JsonValue, Error> {
        read_graph(&self.records, &self.heads, now, detail, budget_bytes)
    }

    /// `store.roots({ now })` — every root in this store with why, with the
    /// RULED horizon wired in (the only place it is), and the applied
    /// horizon carried beside the count (`horizon_ms`).
    pub fn roots(&self, now: f64) -> Result<WalkOutcome<CollectedRoots>, Error> {
        self.roots_closing(now, &[])
    }

    /// [`Self::roots`] as if the named heads were already closed — the
    /// read-only preview a retention-aware `gc --dry-run` needs.
    pub fn roots_closing(
        &self,
        now: f64,
        closing_heads: &[String],
    ) -> Result<WalkOutcome<CollectedRoots>, Error> {
        let horizon = JournalHorizon::for_journal(&self.journal, now, None)?; // MUTANT:roots-product-wires-a-horizon
        let read_intent = || -> Result<Option<JsonValue>, Error> {
            // <root>/restore/restore-intent.json — ENOENT is a
            // recognized absence; an intent file that EXISTS and cannot be
            // read is a root we cannot enumerate. Read through the rooted
            // handle under the restore-intent budget: a symlinked intent is
            // a typed refusal, never followed.
            match self.fs.read_file(
                "restore/restore-intent.json",
                checkpoint_fs::ByteBudget::RESTORE_INTENT,
            )? {
                Some(bytes) => {
                    let text = String::from_utf8(bytes).map_err(|_| {
                        refusal(
                            "json/invalid-utf8",
                            "input is not valid UTF-8",
                            JsonObject::new(),
                        )
                    })?;
                    Ok(Some(checkpoint_format::parse_json(&text)?))
                }
                None => Ok(None),
            }
        };
        let found = collect_roots(
            &self.walk_stores(),
            Some(&read_intent),
            Some(&horizon),
            closing_heads,
        )?;
        // The number that was applied, carried beside the count.
        Ok(match found {
            WalkOutcome::Complete(mut collected) => {
                collected
                    .journal
                    .set("horizon_ms", JsonValue::Int(JOURNAL_HORIZON_MS as i64));
                WalkOutcome::Complete(collected)
            }
            other => other,
        })
    }

    /// [`Self::reachable`] that lists a reached blob even if it is missing
    /// (see [`crate::reachability::reachable_objects_lenient`]).
    pub fn reachable_lenient(
        &self,
        roots: &[Root],
    ) -> Result<WalkOutcome<crate::reachability::LenientReach>, Error> {
        crate::reachability::reachable_objects_lenient(&self.walk_stores(), roots)
    }

    /// `store.reachable(roots)` — the one reachability answer.
    pub fn reachable(&self, roots: &[Root]) -> Result<WalkOutcome<ReachableSet>, Error> {
        reachable_objects(&self.walk_stores(), roots)
    }

    /// `divergence` between two checkpoint ids (see [`crate::graph::divergence`]).
    pub fn divergence(
        &self,
        a_id: &str,
        b_id: &str,
        limit: Option<usize>,
    ) -> Result<crate::graph::Divergence, Error> {
        crate::graph::divergence(&self.records, a_id, b_id, limit.or(Some(DIVERGENCE_LIMIT)))
    }
}

/// What `store.resolve` found the reference to be (`{kind: "head" |
/// "checkpoint", ...}` — the wire strings are pinned).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResolutionKind {
    /// The reference named a head.
    Head,
    /// The reference resolved to a checkpoint id/serial.
    Checkpoint,
}

impl ResolutionKind {
    /// The pinned wire string (`head` / `checkpoint`).
    pub fn as_str(self) -> &'static str {
        match self {
            ResolutionKind::Head => "head",
            ResolutionKind::Checkpoint => "checkpoint",
        }
    }
}

/// `store.resolve` result: `{kind: "head"|"checkpoint", head, id}`.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolution {
    pub kind: ResolutionKind,
    pub head: Option<String>,
    pub id: String,
}

impl Resolution {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("kind", JsonValue::from(self.kind.as_str())),
            (
                "head",
                self.head
                    .as_deref()
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
            ),
            ("id", JsonValue::from(self.id.as_str())),
        ]))
    }
}

/// Re-exported defaults so callers see the pinned numbers in one place.
pub mod defaults {
    pub use crate::graph::DIVERGENCE_LIMIT;
    pub use crate::graph::{GraphDetail, DEFAULT_GRAPH_BUDGET_BYTES};
    pub use crate::records::TRAVERSE_LIMIT;
}
