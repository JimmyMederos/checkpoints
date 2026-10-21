//! Expected-doc loading.
//!
//! The expected files are canonical JSON written by the engine's own
//! `canonicalize` (plus one trailing newline), so `checkpoint_format`'s
//! parser reads them directly — integers are safe by corpus construction.
//! This module is a thin typed door over the raw document; the ANSWER
//! semantics live in [`crate::answers`] and [`crate::compare`].

use std::path::Path;

use checkpoint_format::value::{JsonObject, JsonValue};

/// One parsed expected document (`expected/<name>.json`).
#[derive(Debug, Clone)]
pub struct ExpectedDoc {
    pub name: String,
    doc: JsonValue,
}

impl ExpectedDoc {
    /// Parse one expected file.
    pub fn load(name: &str, file: &Path) -> Result<ExpectedDoc, String> {
        let text = std::fs::read_to_string(file)
            .map_err(|err| format!("cannot read {}: {err}", file.display()))?;
        let doc = checkpoint_format::parse_json(&text)
            .map_err(|err| format!("{} does not parse: {}", file.display(), err.message))?;
        if doc.as_object().is_none() {
            return Err(format!("{}: expected doc is not an object", file.display()));
        }
        Ok(ExpectedDoc {
            name: name.to_string(),
            doc,
        })
    }

    fn get(&self, key: &str) -> Option<&JsonValue> {
        self.doc.as_object().and_then(|o| o.get(key))
    }

    /// The `answers` object (every key is an answer the gate must account
    /// for — unknown keys are never silently skipped).
    pub fn answers(&self) -> Result<&JsonObject, String> {
        self.get("answers")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| format!("{}: expected doc carries no answers object", self.name))
    }

    /// The pinned answer clock, `constants.answer_now_ms`, as epoch ms.
    pub fn answer_now_ms(&self) -> Result<f64, String> {
        self.get("constants")
            .and_then(JsonValue::as_object)
            .and_then(|c| c.get("answer_now_ms"))
            .and_then(JsonValue::as_int)
            .map(|ms| ms as f64)
            .ok_or_else(|| {
                format!(
                    "{}: expected doc carries no constants.answer_now_ms",
                    self.name
                )
            })
    }

    /// A string constant out of the `constants` block (e.g. `key_id`).
    /// Integers render as ECMAScript `String(n)` would (the corpus pins
    /// `key_version: 1` as a number, not a string).
    pub fn constant_str(&self, key: &str) -> Result<String, String> {
        match self
            .get("constants")
            .and_then(JsonValue::as_object)
            .and_then(|c| c.get(key))
        {
            Some(JsonValue::Str(text)) => Ok(text.clone()),
            Some(JsonValue::Int(n)) => Ok(n.to_string()),
            _ => Err(format!(
                "{}: expected doc carries no constants.{key}",
                self.name
            )),
        }
    }

    /// A raw constant out of the `constants` block (for structured values —
    /// e.g. the `producer` object).
    pub fn constant(&self, key: &str) -> Result<&JsonValue, String> {
        self.get("constants")
            .and_then(JsonValue::as_object)
            .and_then(|c| c.get(key))
            .ok_or_else(|| format!("{}: expected doc carries no constants.{key}", self.name))
    }
}
