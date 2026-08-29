//! `HeadStoreReader` — the read side of `heads.mjs`.
//!
//! Read-only nucleus: no create/move/setPromoted/delete/setCurrent.
//!
//! Ported behaviors:
//! - `read`/`exists`/`current`: plain `JSON.parse` semantics (the JS does no
//!   field validation here); ENOENT is the one recognized absence —
//!   `head/missing` for `read`, `false` for `exists`, `None` for `current`;
//!   every other I/O error propagates;
//! - `list`: every `*.json` file parsed, sorted by
//!   `name.localeCompare(name)` — ported as `locale_compare_ascii` (ICU
//!   root collation over ASCII; see the ambiguity register #1/#8 note in the
//!   crate docs). A head file whose `name` is not a string crashes the JS
//!   sort with a raw `TypeError`; here it is the typed `head/bad-shape`
//!   refusal (the Rust spelling of that raw throw, register #16).
//!
//! `divergence` is an ancestry walk over the RECORD DAG, not a head
//! operation — it lives in [`crate::graph`] with the other DAG walks.

use std::path::Path;

use checkpoint_format::heads::head_filename;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind};

use crate::error::{refusal, Error};
use crate::js::js_strict_eq;
use crate::store_fs::{eisdir, member_rel, split_root, StoreFs};
use crate::text::locale_compare_ascii;

/// What `current-head.json` said, with the JS undefined/null distinction
/// preserved: an absent FILE reads as `null` in JS (emitted as
/// `"current":null`), while a present file with no `name` key yields
/// `undefined` (the key is OMITTED by `JSON.stringify`). Different bytes —
/// so different variants here.
#[derive(Debug, Clone, PartialEq)]
pub enum CurrentHead {
    /// No `current-head.json` (JS: `null`).
    Absent,
    /// The file parsed but carried no usable `name` (JS: `undefined`).
    NoName,
    /// The `name` value, exactly as stored (JS returns it unvalidated).
    Name(JsonValue),
}

/// The read side of `HeadStore`. All reads go through [`StoreFs`] (the
/// rooted handle at the store root): a symlinked `heads/` directory, head
/// file, or `current-head.json` is a typed refusal, never followed (F-4);
/// head bytes are read under `ByteBudget::HEAD`, the current-head file under
/// `ByteBudget::CURRENT_HEAD` (§8/B1).
pub struct HeadStoreReader {
    fs: StoreFs,
    /// The heads directory's own name as a rooted-path prefix (`"heads"`).
    prefix: String,
    /// `current-head.json` as a root-relative path.
    current_rel: String,
}

impl HeadStoreReader {
    pub(crate) fn from_authority(
        authority: &checkpoint_fs::PlatformRootedDir,
        current_file: impl AsRef<Path>,
    ) -> Result<Self, checkpoint_format::CheckpointError> {
        Ok(HeadStoreReader {
            fs: StoreFs::from_authority(authority)?,
            prefix: "heads".to_string(),
            current_rel: current_file
                .as_ref()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        })
    }

    pub fn new(heads_dir: impl AsRef<Path>, current_file: impl AsRef<Path>) -> Self {
        let (root, prefix) = split_root(heads_dir.as_ref());
        let current_rel = current_file
            .as_ref()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        HeadStoreReader {
            fs: StoreFs::open(&root),
            prefix,
            current_rel,
        }
    }

    /// `heads/<encodeURIComponent(name)>.json` after the name gate.
    fn rel_for(&self, name: &str) -> Result<String, Error> {
        Ok(member_rel(&self.prefix, &head_filename(name)?))
    }

    /// `exists`: ENOENT is the one recognized absence; the name-gate refusal
    /// and every other I/O error propagate (this answer is a write
    /// permission in the full engine — it must not guess). The JS readFile
    /// probe fails EISDIR on a directory named like a head — reproduced; a
    /// symlinked head file is the F-4 typed refusal, never followed.
    pub fn exists(&self, name: &str) -> Result<bool, Error> {
        let rel = self.rel_for(name)?;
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

    /// `read`: plain parse, no field validation (like the JS). ENOENT →
    /// `head/missing`; malformed JSON propagates as the typed `json/*`
    /// spelling of the JS raw `SyntaxError`. Read under `ByteBudget::HEAD`.
    pub fn read(&self, name: &str) -> Result<JsonValue, Error> {
        let rel = self.rel_for(name)?;
        let bytes = match self.fs.read_file(&rel, ByteBudget::HEAD)? {
            Some(bytes) => bytes,
            None => {
                return Err(refusal(
                    "head/missing",
                    format!("no head named {name}"),
                    JsonObject::from([("name", JsonValue::from(name))]),
                ));
            }
        };
        let text = String::from_utf8(bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::new(),
            )
        })?;
        Ok(checkpoint_format::parse_json(&text)?)
    }

    /// `list`: every `*.json` head file, parsed and sorted by
    /// `name.localeCompare(name)`. An absent heads directory is an empty
    /// store; an unreadable one propagates.
    pub fn list(&self) -> Result<Vec<JsonValue>, Error> {
        let entries = match self.fs.read_dir(&self.prefix)? {
            Some(entries) => entries,
            None => return Ok(Vec::new()),
        };
        let mut heads = Vec::new();
        for entry in entries {
            let name = entry.name.to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            // A directory named `*.json` fails the JS readFile probe EISDIR —
            // reproduce it; a symlinked entry is the F-4 typed refusal.
            if entry.kind == EntryKind::Dir {
                return Err(eisdir().into());
            }
            // A vanished entry is ENOENT propagated, exactly as the old
            // `std::fs::read(entry.path())?` did (R3 race, never a panic).
            let bytes = match self
                .fs
                .read_file(&member_rel(&self.prefix, &name), ByteBudget::HEAD)?
            {
                Some(bytes) => bytes,
                None => {
                    return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
                }
            };
            let text = String::from_utf8(bytes).map_err(|_| {
                refusal(
                    "json/invalid-utf8",
                    "input is not valid UTF-8",
                    JsonObject::new(),
                )
            })?;
            heads.push(checkpoint_format::parse_json(&text)?);
        }
        // The JS sort key is `a.name`; a head file whose `name` is not a
        // string crashes JS with a raw TypeError mid-sort. Spell it typed
        // (register #16) BEFORE sorting, so the comparator stays total.
        for head in &heads {
            if crate::js::js_field(head, "name")
                .and_then(JsonValue::as_str)
                .is_none()
            {
                return Err(refusal(
                    "head/bad-shape",
                    "head field \"name\" must be a string",
                    JsonObject::from([
                        ("field", JsonValue::from("name")),
                        ("expected", JsonValue::from("a string")),
                    ]),
                ));
            }
        }
        // JS stable-sorts by a.name.localeCompare(b.name). Rust's sort_by is
        // stable as well; residual ICU-equal ties are impossible for distinct
        // ASCII names (primary+tertiary distinguish case variants), and for
        // out-of-alphabet names the residual order is the readdir order — the
        // same unreplicable-across-platforms input JS falls back to
        // (ambiguity register #8).
        heads.sort_by(|a, b| {
            let an = crate::js::js_field(a, "name")
                .and_then(JsonValue::as_str)
                .expect("names pre-checked");
            let bn = crate::js::js_field(b, "name")
                .and_then(JsonValue::as_str)
                .expect("names pre-checked");
            locale_compare_ascii(an, bn)
        });
        Ok(heads)
    }

    /// `current`: the name in `current-head.json`. Absent file →
    /// [`CurrentHead::Absent`] (JS `null`); every other error — including a
    /// malformed file — propagates rather than reading as "no current head".
    /// Read under `ByteBudget::CURRENT_HEAD`; a symlinked file is refused
    /// typed, never followed (F-4).
    pub fn current(&self) -> Result<CurrentHead, Error> {
        let bytes = match self
            .fs
            .read_file(&self.current_rel, ByteBudget::CURRENT_HEAD)?
        {
            Some(bytes) => bytes,
            None => return Ok(CurrentHead::Absent),
        };
        let text = String::from_utf8(bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::new(),
            )
        })?;
        let value = checkpoint_format::parse_json(&text)?;
        if value.is_null() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "current-head.json must contain an object",
            )
            .into());
        }
        // JS: `JSON.parse(...).name` — no validation, undefined if absent.
        Ok(match crate::js::js_field(&value, "name") {
            Some(name) => CurrentHead::Name(name.clone()),
            None => CurrentHead::NoName,
        })
    }
}

/// Shared strict-equality helper for head-name vs current-name comparisons
/// (`head.name === current`), where `current` carries the JS null/undefined
/// distinction.
pub fn name_is_current(name: &JsonValue, current: &CurrentHead) -> bool {
    match current {
        // `x === null` / `x === undefined` are false for any head name.
        CurrentHead::Absent | CurrentHead::NoName => false,
        CurrentHead::Name(value) => js_strict_eq(name, value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_name_comparison_preserves_null_undefined() {
        let name = JsonValue::from("main");
        assert!(!name_is_current(&name, &CurrentHead::Absent));
        assert!(!name_is_current(&name, &CurrentHead::NoName));
        assert!(name_is_current(
            &name,
            &CurrentHead::Name(JsonValue::from("main"))
        ));
        // `===` has no coercion: a non-string current never matches.
        assert!(!name_is_current(
            &name,
            &CurrentHead::Name(JsonValue::Int(0))
        ));
        assert!(!name_is_current(
            &name,
            &CurrentHead::Name(JsonValue::from("other"))
        ));
        let current = CurrentHead::Name(JsonValue::Array(Vec::new()));
        let CurrentHead::Name(aliased) = &current else {
            unreachable!()
        };
        assert!(!name_is_current(aliased, &current));
    }
}
