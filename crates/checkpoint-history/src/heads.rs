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
//!   `name.localeCompare(name)` — ported as [`locale_compare_ascii`] (ICU
//!   root collation over ASCII; see the ambiguity register #1/#8 note in the
//!   crate docs). A head file whose `name` is not a string crashes the JS
//!   sort with a raw `TypeError`; here it is the typed `head/bad-shape`
//!   refusal (the Rust spelling of that raw throw, register #16).
//!
//! `divergence` is an ancestry walk over the RECORD DAG, not a head
//! operation — it lives in [`crate::graph`] with the other DAG walks.

use std::path::{Path, PathBuf};

use checkpoint_format::heads::head_filename;
use checkpoint_format::{JsonObject, JsonValue};

use crate::error::{refusal, Error};
use crate::js::js_strict_eq;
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

/// The read side of `HeadStore`.
pub struct HeadStoreReader {
    dir: PathBuf,
    current_file: PathBuf,
}

impl HeadStoreReader {
    pub fn new(heads_dir: impl AsRef<Path>, current_file: impl AsRef<Path>) -> Self {
        HeadStoreReader {
            dir: heads_dir.as_ref().to_path_buf(),
            current_file: current_file.as_ref().to_path_buf(),
        }
    }

    /// `heads/<encodeURIComponent(name)>.json` after the name gate.
    fn path_for(&self, name: &str) -> Result<PathBuf, Error> {
        Ok(self.dir.join(head_filename(name)?))
    }

    /// `exists`: ENOENT is the one recognized absence; the name-gate refusal
    /// and every other I/O error propagate (this answer is a write
    /// permission in the full engine — it must not guess).
    pub fn exists(&self, name: &str) -> Result<bool, Error> {
        let path = self.path_for(name)?;
        match std::fs::read(&path) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// `read`: plain parse, no field validation (like the JS). ENOENT →
    /// `head/missing`; malformed JSON propagates as the typed `json/*`
    /// spelling of the JS raw `SyntaxError`.
    pub fn read(&self, name: &str) -> Result<JsonValue, Error> {
        let path = self.path_for(name)?;
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(refusal(
                    "head/missing",
                    format!("no head named {name}"),
                    JsonObject::from([("name", JsonValue::from(name))]),
                ));
            }
            Err(err) => return Err(err.into()),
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
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut heads = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            let bytes = std::fs::read(entry.path())?;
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
    pub fn current(&self) -> Result<CurrentHead, Error> {
        let bytes = match std::fs::read(&self.current_file) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CurrentHead::Absent)
            }
            Err(err) => return Err(err.into()),
        };
        let text = String::from_utf8(bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::new(),
            )
        })?;
        let value = checkpoint_format::parse_json(&text)?;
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
    }
}
