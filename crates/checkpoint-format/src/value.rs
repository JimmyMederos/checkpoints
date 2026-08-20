//! The persisted JSON value model.
//!
//! Sufficient for every entity the engine persists: null, boolean, integer,
//! string, array, object. There is deliberately NO float variant: the JS
//! engine's canonical encoding accepts integers only, so a JSON number that is
//! not an integer never becomes a [`JsonValue`] — the parser refuses it with
//! the same `canonical/non-integer` / `canonical/unsafe-integer` codes the JS
//! raises at canonicalize time (see `parse` and the crate-level docs for why
//! the refusal point can move without changing observable behavior).
//!
//! An [`Int`](JsonValue::Int) constructed directly in Rust can still be out of
//! the safe-integer range; `canonicalize` re-checks the range before
//! rendering, exactly like the JS does.

/// A persisted JSON value. Integers only, by construction.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    /// An integer. Values arriving through the parser are already inside the
    /// JS safe-integer range (|n| ≤ 2^53−1); values constructed directly are
    /// range-checked at canonicalize time.
    Int(i64),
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

/// A JSON object: insertion-ordered string keys, JS `Object` semantics.
///
/// Setting a key that already exists replaces its value and KEEPS the
/// original position — the same thing `JSON.parse` does with a duplicate key
/// (last value wins, first position kept). Position only matters for
/// observability here, since canonicalization sorts keys anyway.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JsonObject {
    entries: Vec<(String, JsonValue)>,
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
        self.entries.iter().any(|(k, _)| k == key)
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Insert or replace, JS-style: a replaced key keeps its first position.
    pub fn set(&mut self, key: impl Into<String>, value: JsonValue) {
        let key = key.into();
        if let Some(entry) = self.entries.iter_mut().find(|(k, _)| *k == key) {
            entry.1 = value;
        } else {
            self.entries.push((key, value));
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<JsonValue> {
        let index = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(index).1)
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
}
