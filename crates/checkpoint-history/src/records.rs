//! `RecordStoreReader` — the read side of record handling.
//!
//! Read-only nucleus: no mint, no writes. Behaviors:
//! - shard scan (`records/<hh>/<id>.json`); ENOENT directory = empty store,
//!   every other listing error propagates (absent ≠ unreadable);
//! - `list_ids` sorted by UTF-16 code unit (the ECMAScript default comparator);
//! - `read` = strict decode via `checkpoint-format` (schema-major gate and
//!   both hash verifications), ENOENT → `record/missing`;
//! - `resolve`: full id or lowercase hex serial prefix; ambiguity REFUSES
//!   with the sorted candidate list, never a best match;
//! - `traverse`: bounded ancestry walk (default 100) with pruned-parent
//!   reporting and complete/truncated honesty;
//! - `assert_acyclic_chain`: per-path cycle detection; diamonds are legal.
//!
//! `mint_serial` is read-only (it derives a display value from the id
//! population) and is included so the display value is computed in one place;
//! the WRITE path that consumes it belongs to the store crate.

use std::collections::HashSet;
use std::path::Path;

use checkpoint_format::records::{decode_record, CheckpointRecord, MIN_SERIAL_LENGTH};
use checkpoint_format::{JsonObject, JsonValue, RecordId};
use checkpoint_fs::{ByteBudget, EntryKind};

use crate::error::{refusal, Error};
use crate::js::{bad_id, checked_record_id, first_parent_js, js_map_key, js_strict_eq, js_string};
use crate::store_fs::{eisdir, member_rel, split_root, StoreFs};
use crate::text::utf16_cmp;

/// Default ancestry-walk bound (`traverse`'s `limit = 100`).
pub const TRAVERSE_LIMIT: usize = 100;

/// `readIfPresent` result: `present` carries the verified record, `pruned`
/// means the bytes are gone (thinned or never here) — reported, never
/// silently treated as the end of the line.
#[derive(Debug, Clone)]
pub struct ReadEntry {
    /// Post-gate by construction: every read path runs the `record/bad-id`
    /// gate before an entry exists.
    pub id: RecordId,
    pub state: EntryState,
    pub record: Option<CheckpointRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryState {
    Present,
    Pruned,
}

impl EntryState {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryState::Present => "present",
            EntryState::Pruned => "pruned",
        }
    }
}

impl ReadEntry {
    /// The wire shape `{id, state, record}`.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("id", JsonValue::from(self.id.as_str())),
            ("state", JsonValue::from(self.state.as_str())),
            (
                "record",
                self.record
                    .as_ref()
                    .map(|r| JsonValue::Object(r.value().clone()))
                    .unwrap_or(JsonValue::Null),
            ),
        ]))
    }
}

/// The read side of `RecordStore`. All reads go through [`StoreFs`] (the
/// rooted handle at the store root): a symlinked `records/` directory or
/// record file is a typed `fs/type-mismatch` refusal, never followed,
/// and record bytes are read under `ByteBudget::RECORD` (§8/B1).
pub struct RecordStoreReader {
    fs: StoreFs,
    /// The records directory's own name as a rooted-path prefix (`"records"`).
    prefix: String,
}

impl RecordStoreReader {
    pub(crate) fn from_authority(
        authority: &checkpoint_fs::PlatformRootedDir,
    ) -> Result<Self, checkpoint_format::CheckpointError> {
        Ok(RecordStoreReader {
            fs: StoreFs::from_authority(authority)?,
            prefix: "records".to_string(),
        })
    }

    pub fn new(records_dir: impl AsRef<Path>) -> Self {
        let (root, prefix) = split_root(records_dir.as_ref());
        RecordStoreReader {
            fs: StoreFs::open(&root),
            prefix,
        }
    }

    /// `records/<hh>/<id>.json` after the id gate (`#pathFor`), as a
    /// root-relative path for the rooted handle.
    fn rel_for(&self, id: &JsonValue) -> Result<String, Error> {
        let id = checked_record_id(id)?;
        Ok(member_rel(&self.prefix, &format!("{}/{id}.json", &id[..2])))
    }

    /// Ids in the shard a prefix selects; the whole store when the prefix is
    /// short (`#idsForPrefix`). ENOENT shard = absent; anything else
    /// propagates — an unreadable shard must never read as an empty one.
    fn ids_for_prefix(&self, prefix: &str) -> Result<Vec<String>, Error> {
        // prefix.length is a UTF-16 code-unit count; slice likewise.
        let shards: Vec<String> = if prefix.encode_utf16().count() >= 2 {
            vec![crate::text::utf16_prefix(prefix, 2)]
        } else {
            self.shards()?
        };
        let mut ids = Vec::new();
        for shard in shards {
            let entries = match self.fs.read_dir(&member_rel(&self.prefix, &shard))? {
                Some(entries) => entries,
                None => continue,
            };
            for entry in entries {
                // Directory names are decoded lossily to UTF-8.
                let name = entry.name.to_string_lossy().into_owned();
                if let Some(id) = name.strip_suffix(".json") {
                    ids.push(id.to_string());
                }
            }
        }
        Ok(ids)
    }

    /// Subdirectory names of the records dir (`#shards`); ENOENT = empty. The
    /// enumeration's lstat types replace `file_type().is_dir()`: a symlinked
    /// shard is skipped (a symlink is not a directory entry here).
    fn shards(&self) -> Result<Vec<String>, Error> {
        let entries = match self.fs.read_dir(&self.prefix)? {
            Some(entries) => entries,
            None => return Ok(Vec::new()),
        };
        let mut names = Vec::new();
        for entry in entries {
            let is_dir = match entry.kind {
                EntryKind::Dir => true,
                EntryKind::Unknown => matches!(
                    self.fs.metadata(&member_rel(
                        &self.prefix,
                        &entry.name.to_string_lossy()
                    ))?,
                    Some(meta) if meta.kind == EntryKind::Dir
                ),
                _ => false,
            };
            if is_dir {
                names.push(entry.name.to_string_lossy().into_owned());
            }
        }
        Ok(names)
    }

    /// All ids, sorted with the ECMAScript default comparator.
    pub fn list_ids(&self) -> Result<Vec<String>, Error> {
        let mut ids = self.ids_for_prefix("")?;
        ids.sort_by(|a, b| utf16_cmp(a, b));
        Ok(ids)
    }

    /// Presence test. ENOENT = false; every I/O error propagates (`has`).
    pub fn has(&self, id: &RecordId) -> Result<bool, Error> {
        self.has_value(&JsonValue::from(id.as_str()))
    }

    fn has_value(&self, id: &JsonValue) -> Result<bool, Error> {
        let rel = self.rel_for(id)?;
        // Presence is probed with a read (not stat): a directory named like a
        // record fails EISDIR and PROPAGATES. A SYMLINKED record file is the
        // typed refusal; the rooted lstat never follows it.
        match self.fs.metadata(&rel)? {
            None => Ok(false),
            Some(meta) => match meta.kind {
                EntryKind::File => Ok(true),
                EntryKind::Dir => Err(eisdir().into()),
                other => {
                    Err(
                        checkpoint_fs::error::type_mismatch(&rel, "regular file", other.describe())
                            .into(),
                    )
                }
            },
        }
    }

    /// Strict read: parse, schema-major gate, both hash verifications
    /// (`read`). ENOENT → `record/missing`; malformed JSON is the typed
    /// `json/*` spelling of a raw `SyntaxError` (see format crate docs).
    /// The bytes are read under `ByteBudget::RECORD` (§8): an oversized
    /// record refuses `fs/budget-exceeded`, a symlinked one `fs/type-mismatch`.
    pub fn read(&self, id: &RecordId) -> Result<CheckpointRecord, Error> {
        self.read_value(&JsonValue::from(id.as_str()))
    }

    /// `read` over a raw value — the walks' cursors carry ECMAScript value
    /// semantics (a non-string id hits the same `record/bad-id` gate the
    /// regex coercion produces).
    pub(crate) fn read_value(&self, id: &JsonValue) -> Result<CheckpointRecord, Error> {
        let rel = self.rel_for(id)?;
        let text = match self.fs.read_file(&rel, ByteBudget::RECORD)? {
            Some(bytes) => bytes,
            None => {
                return Err(refusal(
                    "record/missing",
                    format!("checkpoint {} is not in this store", js_string(id)),
                    JsonObject::from([("id", id.clone())]),
                ));
            }
        };
        // A lossy UTF-8 read would change content; the format crate's
        // parser refuses invalid UTF-8 instead.
        let text = String::from_utf8(text).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::new(),
            )
        })?;
        let record = decode_record(&text)?;
        // Both hashes are over the record's OWN content, so a valid record
        // copied to another record's name verifies on its own (H129). The
        // read is bound to the id it was asked for: a file that is not the
        // record its name says is a statement about the bytes (verify reads
        // this code as damaged), never that record.
        let found = record.id();
        if id.as_str() != Some(found.as_str()) {
            return Err(refusal(
                "record/misfiled",
                format!(
                    "the file for checkpoint {} holds checkpoint {found}",
                    js_string(id)
                ),
                JsonObject::from([
                    ("id", id.clone()),
                    ("found", JsonValue::from(found.as_str())),
                ]),
            ));
        }
        Ok(record)
    }

    /// Byte length of the record file: lstat
    /// through the root handle, never following a symlink. Absent is the
    /// ENOENT-shaped error the walk turns into cannot-tell, never a coerced 0.
    pub fn byte_size(&self, id: &RecordId) -> Result<u64, Error> {
        let rel = self.rel_for(&JsonValue::from(id.as_str()))?;
        match self.fs.metadata(&rel)? {
            Some(meta) if meta.kind == EntryKind::File => Ok(meta.len),
            None => Err(std::io::Error::from(std::io::ErrorKind::NotFound).into()),
            Some(meta) => {
                Err(
                    checkpoint_fs::error::type_mismatch(&rel, "regular file", meta.kind.describe())
                        .into(),
                )
            }
        }
    }

    /// `read`, but a thinned/absent record answers `pruned` instead of
    /// throwing.
    pub fn read_if_present(&self, id: &RecordId) -> Result<ReadEntry, Error> {
        self.read_if_present_value(&JsonValue::from(id.as_str()))
    }

    /// `read_if_present` over a raw ECMAScript value (see [`RecordStoreReader::read_value`]).
    pub(crate) fn read_if_present_value(&self, id: &JsonValue) -> Result<ReadEntry, Error> {
        if !self.has_value(id)? {
            let JsonValue::Str(id) = id else {
                return Err(bad_id(id)); // unreachable: has_value gated already
            };
            return Ok(ReadEntry {
                id: RecordId::new(id.clone())?, // infallible: gated above
                state: EntryState::Pruned,
                record: None,
            });
        }
        let record = self.read_value(id)?;
        let JsonValue::Str(id) = id else {
            return Err(bad_id(id));
        };
        Ok(ReadEntry {
            id: RecordId::new(id.clone())?, // infallible: gated above
            state: EntryState::Present,
            record: Some(record),
        })
    }

    /// The shortest unique display serial for `id`, at least 8 hex chars,
    /// extended until no OTHER known id shares the prefix.
    /// Read-only: derives a display value from the id population.
    pub fn mint_serial(&self, id: &str) -> Result<String, Error> {
        let siblings: Vec<String> = self
            .ids_for_prefix(&crate::text::utf16_prefix(id, 2))?
            .into_iter()
            .filter(|other| other != id)
            .collect();
        let mut length = MIN_SERIAL_LENGTH;
        while length < id.encode_utf16().count()
            && siblings.iter().any(|other| {
                crate::text::utf16_prefix(other, length) == crate::text::utf16_prefix(id, length)
            })
        {
            length += 1;
        }
        Ok(crate::text::utf16_prefix(id, length))
    }

    /// Resolve a full id or a short serial prefix. More than one candidate is
    /// a refusal listing them all — never a best match (`resolve`).
    ///
    /// The success value is a validated [`RecordId`]. A FOREIGN store could
    /// keep a non-hex `<name>.json` file; this crate refuses at resolve with
    /// the SAME `record/bad-id` code, message, and detail bytes the read
    /// gate produces (`RecordId::new` IS that gate). Unreachable on any
    /// store the engine wrote.
    pub fn resolve(&self, reference: &str) -> Result<RecordId, Error> {
        // String(reference ?? "").trim().toLowerCase()
        let prefix = reference.trim().to_lowercase();
        if prefix.is_empty()
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(refusal(
                "record/bad-reference",
                format!("not a checkpoint reference: {reference}"),
                JsonObject::from([("reference", JsonValue::from(reference))]),
            ));
        }
        if prefix.len() == 64 {
            if !self.has(&RecordId::new(prefix.clone())?)? {
                return Err(refusal(
                    "record/missing",
                    format!("checkpoint {prefix} is not in this store"),
                    JsonObject::from([("id", JsonValue::from(prefix.as_str()))]),
                ));
            }
            return Ok(RecordId::new(prefix)?); // infallible: 64 lowercase hex
        }
        let mut candidates: Vec<String> = self
            .ids_for_prefix(&prefix)?
            .into_iter()
            .filter(|id| id.starts_with(&prefix))
            .collect();
        if candidates.is_empty() {
            return Err(refusal(
                "record/missing",
                format!("no checkpoint matches {prefix}"),
                JsonObject::from([("prefix", JsonValue::from(prefix.as_str()))]),
            ));
        }
        if candidates.len() > 1 {
            candidates.sort_by(|a, b| utf16_cmp(a, b));
            return Err(refusal(
                "record/ambiguous-reference",
                format!("{prefix} matches {} checkpoints", candidates.len()),
                JsonObject::from([
                    ("prefix", JsonValue::from(prefix.as_str())),
                    (
                        "candidates",
                        JsonValue::Array(
                            candidates
                                .iter()
                                .map(|c| JsonValue::from(c.as_str()))
                                .collect(),
                        ),
                    ),
                ]),
            ));
        }
        Ok(RecordId::new(candidates.remove(0))?)
    }

    /// Walk a record's ancestry (`traverse`). A pruned parent is REPORTED as
    /// its own entry and stops the walk; hitting the limit is `truncated`,
    /// and `complete` is honestly `complete && !truncated`.
    pub fn traverse(&self, id: &str, limit: Option<usize>) -> Result<TraverseResult, Error> {
        let limit = limit.unwrap_or(TRAVERSE_LIMIT);
        let mut entries = Vec::new();
        let mut complete = true;
        let mut cursor = Some(JsonValue::from(id));
        while let Some(ref current) = cursor {
            if !crate::js::js_truthy(current) || entries.len() >= limit {
                break;
            }
            let entry = self.read_if_present_value(current)?;
            let pruned = entry.state == EntryState::Pruned;
            let next = if pruned {
                None
            } else {
                // parents[0] ?? null — full ECMAScript value semantics (a string
                // `parents` indexes its first char; see js::first_parent_js).
                first_parent_js(entry.record.as_ref().expect("present entry").value())
            };
            entries.push(entry);
            if pruned {
                complete = false;
                break;
            }
            cursor = next;
        }
        let cursor_left = cursor.as_ref().is_some_and(crate::js::js_truthy);
        let truncated = cursor_left && entries.len() >= limit;
        Ok(TraverseResult {
            entries,
            complete: complete && !truncated,
            truncated,
        })
    }

    /// The store-backed half of the cycle guard (`#assertAcyclic`): parents
    /// come from `readIfPresent`, pruned records contribute no parents.
    /// Proofs are scoped to this check: another mint must detect changes to
    /// persisted ancestors, including corruption and restored pruned records.
    pub fn assert_acyclic(&self, id: &str, parents: &[String]) -> Result<(), Error> {
        let parents: Vec<JsonValue> = parents
            .iter()
            .map(|p| JsonValue::from(p.as_str()))
            .collect();
        assert_acyclic_chain(&JsonValue::from(id), &parents, |current| {
            let entry = self.read_if_present_value(current)?;
            Ok(match entry.state {
                EntryState::Present => {
                    match entry.record.as_ref().and_then(|r| r.value().get("parents")) {
                        Some(JsonValue::Array(parents)) => Some(parents.clone()),
                        // `record.parents` absent/null → no walk.
                        None | Some(JsonValue::Null) => None,
                        // A non-array, non-null `parents` makes the iteration
                        // `for (const parent of …)` throw a raw TypeError
                        // (ambiguity register #16: raw surfaces are unpinned);
                        // spelled here with the mint-side refusal that carries
                        // the same sentence.
                        Some(other) => {
                            return Err(refusal(
                                "record/bad-parents",
                                "parents must be an array",
                                JsonObject::from([("parents", other.clone())]),
                            ))
                        }
                    }
                }
                EntryState::Pruned => None,
            })
        })
    }
}

/// `traverse` result: the entries walked plus the two honesty flags.
#[derive(Debug, Clone)]
pub struct TraverseResult {
    pub entries: Vec<ReadEntry>,
    pub complete: bool,
    pub truncated: bool,
}

/// Per-path cycle detection over a parent lookup.
///
/// A node reached twice is NOT a cycle — it is a shared ancestor, which a
/// diamond produces legitimately. Only a node reached again ON THE SAME PATH
/// is a loop. Nodes are ECMAScript values and compared with `===` semantics (ids are
/// strings on every reachable path; the value generality keeps the
/// function's contract).
pub fn assert_acyclic_chain(
    id: &JsonValue,
    parents: &[JsonValue],
    mut parents_of: impl FnMut(&JsonValue) -> Result<Option<Vec<JsonValue>>, Error>,
) -> Result<(), Error> {
    enum Visit {
        Enter(JsonValue),
        Exit(String),
    }

    let mut settled = HashSet::new();
    let mut path = HashSet::new();
    let mut stack = Vec::new();
    for root in parents {
        stack.push(Visit::Enter(root.clone()));
        while let Some(visit) = stack.pop() {
            let node = match visit {
                Visit::Enter(node) => node,
                Visit::Exit(key) => {
                    path.remove(&key);
                    settled.insert(key);
                    continue;
                }
            };
            let key = js_map_key(&node)?;
            if js_strict_eq(&node, id) || path.contains(&key) {
                // MUTANT:cycle-guard-disabled
                return Err(refusal(
                    "record/cycle",
                    format!(
                        "checkpoint {} would close a parent cycle at {}",
                        js_string(id),
                        js_string(&node)
                    ),
                    JsonObject::from([("id", id.clone()), ("at", node)]),
                ));
            }
            if settled.contains(&key) {
                continue;
            }
            path.insert(key.clone());
            stack.push(Visit::Exit(key));
            for parent in parents_of(&node)?.unwrap_or_default() {
                stack.push(Visit::Enter(parent));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> JsonValue {
        JsonValue::from(v)
    }

    /// A diamond is NOT a cycle: B and C both parent A; D parents B and C.
    #[test]
    fn diamonds_are_legal() {
        let parents_of = |node: &JsonValue| -> Result<Option<Vec<JsonValue>>, Error> {
            Ok(match node.as_str().unwrap_or("") {
                "b" | "c" => Some(vec![s("a")]),
                _ => None,
            })
        };
        assert!(assert_acyclic_chain(&s("d"), &[s("b"), s("c")], parents_of).is_ok());
    }

    #[test]
    fn a_repeated_node_on_one_path_is_a_cycle() {
        let parents_of = |node: &JsonValue| -> Result<Option<Vec<JsonValue>>, Error> {
            Ok(match node.as_str().unwrap_or("") {
                "b" => Some(vec![s("c")]),
                "c" => Some(vec![s("b")]),
                _ => None,
            })
        };
        let err = assert_acyclic_chain(&s("x"), &[s("b")], parents_of).unwrap_err();
        assert_eq!(err.code_string(), "record/cycle");
    }

    #[test]
    fn minting_over_itself_is_a_cycle() {
        let parents_of = |_: &JsonValue| -> Result<Option<Vec<JsonValue>>, Error> { Ok(None) };
        let err = assert_acyclic_chain(&s("a"), &[s("a")], parents_of).unwrap_err();
        assert_eq!(err.code_string(), "record/cycle");
    }
}
