//! The canonical JSON value model plus a finite-number leaf for machine API
//! output and explicitly noncanonical plain GC receipt JSON.
//!
//! Sufficient for every entity the engine persists: null, boolean, integer,
//! string, array, object. Persisted parsing deliberately has no float path: a
//! number that is not a safe integer never comes from the parser. The one
//! [`ApiNumber`] variant is finite by construction and always rejected by
//! canonical entity encoders; it exists solely for non-authoritative machine
//! output and the format-owned plain GC receipt boundary.
//!
//! An [`Int`](JsonValue::Int) constructed directly in Rust can still be out of
//! the safe-integer range; `canonicalize` re-checks the range before
//! rendering.

use std::collections::HashMap;
use std::fmt;

/// A finite number used only by API responses and plain GC receipts.
///
/// The field is private so NaN and infinities cannot enter the value model.
/// Canonical entity serialization rejects this type even when its value is an
/// integer; only API/plain-JSON presentation owners may render it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ApiNumber(f64);

impl ApiNumber {
    /// Admit one finite number. Non-finite values have no
    /// representation and therefore cannot reach a renderer.
    pub fn finite(value: f64) -> Option<Self> {
        value.is_finite().then_some(Self(value))
    }

    /// Apply ECMAScript's `Number(u64)` rounding at an API boundary.
    pub fn from_u64(value: u64) -> Self {
        Self(value as f64)
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

/// A persisted JSON value plus one explicitly non-persistable API number.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    /// An integer. Values arriving through the parser are already inside the
    /// safe-integer range (|n| ≤ 2^53−1); values constructed directly are
    /// range-checked at canonicalize time.
    Int(i64),
    /// Finite machine-output number. Persisted encoders always refuse it.
    ApiNumber(ApiNumber),
    Str(String),
    Array(Vec<JsonValue>),
    Object(JsonObject),
}

impl JsonValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            JsonValue::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_api_number(&self) -> Option<ApiNumber> {
        match self {
            JsonValue::ApiNumber(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            JsonValue::Array(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&JsonObject> {
        match self {
            JsonValue::Object(object) => Some(object),
            _ => None,
        }
    }

    pub fn into_object(self) -> Option<JsonObject> {
        match self {
            JsonValue::Object(object) => Some(object),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, JsonValue::Null)
    }
}

impl From<&str> for JsonValue {
    fn from(s: &str) -> Self {
        JsonValue::Str(s.to_string())
    }
}

impl From<String> for JsonValue {
    fn from(s: String) -> Self {
        JsonValue::Str(s)
    }
}

impl From<i64> for JsonValue {
    fn from(n: i64) -> Self {
        JsonValue::Int(n)
    }
}

impl From<bool> for JsonValue {
    fn from(b: bool) -> Self {
        JsonValue::Bool(b)
    }
}

impl From<Vec<JsonValue>> for JsonValue {
    fn from(entries: Vec<JsonValue>) -> Self {
        JsonValue::Array(entries)
    }
}

impl From<JsonObject> for JsonValue {
    fn from(object: JsonObject) -> Self {
        JsonValue::Object(object)
    }
}

/// A JSON object: insertion-ordered string keys, ECMAScript `Object` semantics.
///
/// Setting a key that already exists replaces its value and KEEPS the
/// original position — the same thing `JSON.parse` does with a duplicate key
/// (last value wins, first position kept). Position only matters for
/// observability here, since canonicalization sorts keys anyway.
#[derive(Clone, Default)]
pub struct JsonObject {
    entries: Vec<(String, JsonValue)>,
    // Allocate the index only once the object outgrows a short scan.
    positions: Option<Box<KeyPositions>>,
}

#[derive(Clone)]
struct KeyPositions(HashMap<String, usize>);

const INDEX_AT: usize = 16;

impl PartialEq for JsonObject {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl fmt::Debug for JsonObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JsonObject")
            .field("entries", &self.entries)
            .finish()
    }
}

impl JsonObject {
    pub fn new() -> Self {
        JsonObject::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.position(key).map(|index| &self.entries[index].1)
    }

    fn position(&self, key: &str) -> Option<usize> {
        match &self.positions {
            Some(positions) => positions.0.get(key).copied(),
            None => self
                .entries
                .iter()
                .position(|(existing, _)| existing == key),
        }
    }

    /// Insert or replace: a replaced key keeps its first position.
    pub fn set(&mut self, key: impl Into<String>, value: JsonValue) {
        let key = key.into();
        if let Some(index) = self.position(&key) {
            self.entries[index].1 = value;
            return;
        }
        if let Some(positions) = &mut self.positions {
            positions.0.insert(key.clone(), self.entries.len());
        }
        self.entries.push((key, value));
        if self.positions.is_none() && self.entries.len() == INDEX_AT {
            let positions = self
                .entries
                .iter()
                .enumerate()
                .map(|(index, (key, _))| (key.clone(), index));
            self.positions = Some(Box::new(KeyPositions(positions.collect())));
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<JsonValue> {
        let index = self.position(key)?;
        let (_, value) = self.entries.remove(index);
        if let Some(positions) = &mut self.positions {
            positions.0.remove(key);
            for (index, (key, _)) in self.entries.iter().enumerate().skip(index) {
                *positions.0.get_mut(key).expect("indexed key") = index;
            }
        }
        Some(value)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(k, _)| k.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &JsonValue)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }
}

impl<const N: usize> From<[(&str, JsonValue); N]> for JsonObject {
    fn from(entries: [(&str, JsonValue); N]) -> Self {
        let mut object = JsonObject::new();
        for (key, value) in entries {
            object.set(key, value);
        }
        object
    }
}

impl FromIterator<(String, JsonValue)> for JsonObject {
    fn from_iter<I: IntoIterator<Item = (String, JsonValue)>>(entries: I) -> Self {
        let mut object = JsonObject::new();
        for (key, value) in entries {
            object.set(key, value);
        }
        object
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_replaces_in_place_like_js() {
        let mut object = JsonObject::new();
        object.set("a", JsonValue::Int(1));
        object.set("b", JsonValue::Int(2));
        object.set("a", JsonValue::Int(3));
        let keys: Vec<&str> = object.keys().collect();
        assert_eq!(keys, ["a", "b"]);
        assert_eq!(object.get("a"), Some(&JsonValue::Int(3)));
    }

    #[test]
    fn remove_works() {
        let mut object = JsonObject::from([("a", JsonValue::Int(1)), ("b", JsonValue::Int(2))]);
        assert_eq!(object.remove("a"), Some(JsonValue::Int(1)));
        assert_eq!(object.remove("a"), None);
        assert_eq!(object.len(), 1);
    }

    #[test]
    fn large_object_keeps_order_and_canonical_bytes() {
        use std::fmt::Write;
        use std::time::Instant;

        const COUNT: i64 = 20_000;
        let start = Instant::now();
        let mut object = JsonObject::new();
        for i in (0..COUNT).rev() {
            object.set(format!("k{i:05}"), JsonValue::Int(i));
        }
        eprintln!("{COUNT} JsonObject::set inserts: {:?}", start.elapsed());

        object.set("k10000", JsonValue::Int(-1));
        assert_eq!(object.remove("k00001"), Some(JsonValue::Int(1)));
        object.set("k00001", JsonValue::Int(1));
        assert_eq!(object.keys().next(), Some("k19999"));
        assert_eq!(object.keys().last(), Some("k00001"));
        assert_eq!(object.keys().nth(9_999), Some("k10000"));
        assert_eq!(object.get("k10000"), Some(&JsonValue::Int(-1)));

        let mut expected = String::from("{");
        for i in 0..COUNT {
            if i != 0 {
                expected.push(',');
            }
            let value = if i == 10_000 { -1 } else { i };
            write!(expected, "\"k{i:05}\":{value}").unwrap();
        }
        expected.push('}');
        assert_eq!(
            crate::canonical_bytes(&JsonValue::Object(object)).unwrap(),
            expected.as_bytes()
        );
    }
}
