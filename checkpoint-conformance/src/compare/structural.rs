pub(super) fn normalize_store_paths(value: &JsonValue, store_root: &Path) -> JsonValue {
    let Ok(text) = checkpoint_format::stringify_json(value) else {
        return value.clone();
    };
    let replaced = text.replace(store_root.to_string_lossy().as_ref(), "$STORE");
    checkpoint_format::parse_json(&replaced).unwrap_or(value.clone())
}

/// First mismatch between two values, as a deterministic JSON-path-ish
/// string; `None` means structurally equal (object key order ignored).
pub fn first_mismatch(expected: &JsonValue, actual: &JsonValue, path: &str) -> Option<String> {
    match (expected, actual) {
        (JsonValue::Null, JsonValue::Null) => None,
        (JsonValue::Bool(a), JsonValue::Bool(b)) if a == b => None,
        (JsonValue::Int(a), JsonValue::Int(b)) if a == b => None,
        (JsonValue::Str(a), JsonValue::Str(b)) if a == b => None,
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!(
                    "{path}: array length expected {} got {}",
                    a.len(),
                    b.len()
                ));
            }
            for (index, (ea, aa)) in a.iter().zip(b.iter()).enumerate() {
                if let Some(found) = first_mismatch(ea, aa, &format!("{path}[{index}]")) {
                    return Some(found);
                }
            }
            None
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            for (key, ea) in a.iter() {
                match b.get(key) {
                    None => return Some(format!("{path}.{key}: missing in the Rust answer")),
                    Some(aa) => {
                        if let Some(found) = first_mismatch(ea, aa, &format!("{path}.{key}")) {
                            return Some(found);
                        }
                    }
                }
            }
            for (key, _) in b.iter() {
                if a.get(key).is_none() {
                    return Some(format!("{path}.{key}: unexpected key in the Rust answer"));
                }
            }
            None
        }
        _ => Some(format!(
            "{path}: expected {} got {}",
            snippet(expected),
            snippet(actual)
        )),
    }
}

/// A short deterministic rendering for evidence strings (no paths, no
/// timestamps — callers pass normalized values).
pub(super) fn snippet(value: &JsonValue) -> String {
    let text = checkpoint_format::stringify_json(value).unwrap_or_else(|_| "?".to_string());
    if text.len() > 120 {
        format!("{}…", &text[..120])
    } else {
        text
    }
}

/// One leaf mismatch: where, what was expected, what the Rust side produced.
pub(super) struct Mismatch {
    pub(super) path: String,
    pub(super) expected: JsonValue,
    pub(super) actual: JsonValue,
}

/// Collect every leaf mismatch (bounded), so a comparator can classify them
/// individually instead of failing on the first.
pub(super) fn mismatches(
    expected: &JsonValue,
    actual: &JsonValue,
    path: &str,
    out: &mut Vec<Mismatch>,
) {
    const CAP: usize = 10;
    if out.len() >= CAP {
        return;
    }
    let leaf = |out: &mut Vec<Mismatch>, path: &str, e: &JsonValue, a: &JsonValue| {
        out.push(Mismatch {
            path: path.to_string(),
            expected: e.clone(),
            actual: a.clone(),
        });
    };
    match (expected, actual) {
        (JsonValue::Null, JsonValue::Null) => {}
        (JsonValue::Bool(a), JsonValue::Bool(b)) if a == b => {}
        (JsonValue::Int(a), JsonValue::Int(b)) if a == b => {}
        (JsonValue::Str(a), JsonValue::Str(b)) if a == b => {}
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            if a.len() != b.len() {
                out.push(Mismatch {
                    path: format!("{path}: array length"),
                    expected: JsonValue::Int(a.len() as i64),
                    actual: JsonValue::Int(b.len() as i64),
                });
                return;
            }
            for (index, (ea, aa)) in a.iter().zip(b.iter()).enumerate() {
                mismatches(ea, aa, &format!("{path}[{index}]"), out);
            }
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            for (key, ea) in a.iter() {
                match b.get(key) {
                    None => leaf(
                        out,
                        &format!("{path}.{key} (missing in the Rust answer)"),
                        ea,
                        &JsonValue::Null,
                    ),
                    Some(aa) => mismatches(ea, aa, &format!("{path}.{key}"), out),
                }
            }
            for (key, ba) in b.iter() {
                if a.get(key).is_none() {
                    leaf(
                        out,
                        &format!("{path}.{key} (unexpected key in the Rust answer)"),
                        &JsonValue::Null,
                        ba,
                    );
                }
            }
        }
        _ => leaf(out, path, expected, actual),
    }
}

/// True for a Node errno spelling (`ENOENT`, `EACCES`, ...) — the
/// format-locked cannot-tell vocabulary of VALID-V1-STORE §7.1.
pub(super) fn looks_like_errno(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}
use std::path::Path;

use checkpoint_format::value::JsonValue;
