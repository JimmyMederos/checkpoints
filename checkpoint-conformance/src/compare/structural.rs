pub(super) fn normalize_store_paths(value: &JsonValue, store_root: &Path) -> JsonValue {
    replace_root_token(value, store_root, "$STORE")
}

/// Replace `root` with `token` in every string of `value`, and spell what
/// follows the token with `/` (the generator wrote its paths with `/`; the
/// platform separator is `\` on Windows). Done on the values, not on their
/// JSON text: there a Windows path's backslashes are already escaped, so the
/// root would never be found.
pub(crate) fn replace_root_token(value: &JsonValue, root: &Path, token: &str) -> JsonValue {
    fn walk(value: &JsonValue, root: &str, token: &str) -> JsonValue {
        match value {
            JsonValue::Str(text) => {
                let replaced = text.replace(root, token);
                if cfg!(windows) && replaced != *text {
                    JsonValue::Str(replaced.replace('\\', "/"))
                } else {
                    JsonValue::Str(replaced)
                }
            }
            JsonValue::Array(items) => {
                JsonValue::Array(items.iter().map(|item| walk(item, root, token)).collect())
            }
            JsonValue::Object(object) => {
                let mut out = checkpoint_format::value::JsonObject::new();
                for (key, item) in object.iter() {
                    out.set(key, walk(item, root, token));
                }
                JsonValue::Object(out)
            }
            other => other.clone(),
        }
    }
    walk(value, root.to_string_lossy().as_ref(), token)
}

/// The commands a message may point the reader at.
const COMMANDS: [&str; 23] = [
    "init",
    "save",
    "restore-files",
    "restore",
    "verify",
    "load",
    "take",
    "gc",
    "upgrade",
    "ws",
    "log",
    "heads",
    "undo",
    "redo",
    "fork",
    "diff",
    "graph",
    "prove",
    "show",
    "journal",
    "delete",
    "overwrite",
    "size-report",
];

/// `text` with every `checkpoint <command>` spelled `ckpt <command>`.
pub fn with_product_command_name(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("checkpoint ") {
        let after = &rest[at + "checkpoint ".len()..];
        let named = COMMANDS.iter().find(|command| {
            after.starts_with(**command)
                && !after[command.len()..]
                    .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-')
        });
        out.push_str(&rest[..at]);
        out.push_str(if named.is_some() {
            "ckpt "
        } else {
            "checkpoint "
        });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// First mismatch between two values, as a deterministic JSON-path-ish
/// string; `None` means structurally equal (object key order ignored).
pub fn first_mismatch(expected: &JsonValue, actual: &JsonValue, path: &str) -> Option<String> {
    match (expected, actual) {
        (JsonValue::Null, JsonValue::Null) => None,
        (JsonValue::Bool(a), JsonValue::Bool(b)) if a == b => None,
        (JsonValue::Int(a), JsonValue::Int(b)) if a == b => None,
        (JsonValue::Str(a), JsonValue::Str(b)) if a == b => None,
        // The corpus was written by the retired tool, whose command was
        // `checkpoint`; the product's is `ckpt`. A pointer to another command
        // in a message may differ by that name and nothing else.
        (JsonValue::Str(a), JsonValue::Str(b)) if with_product_command_name(a) == *b => None,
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
        // Cut on a character boundary: slicing UTF-8 at a fixed byte offset
        // panics inside a multi-byte character (#76).
        let cut = (0..=120)
            .rev()
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(0);
        format!("{}…", &text[..cut])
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
/// format-locked cannot-tell vocabulary of STORE-FORMAT §7.1.
pub(super) fn looks_like_errno(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}
use std::path::Path;

use checkpoint_format::value::JsonValue;

#[cfg(test)]
mod command_name_tests {
    use super::*;

    #[test]
    fn only_the_command_name_is_forgiven() {
        assert_eq!(
            with_product_command_name("run `checkpoint verify` or checkpoint restore-files now"),
            "run `ckpt verify` or ckpt restore-files now"
        );
        // A checkpoint that is not followed by a command is left alone.
        assert_eq!(
            with_product_command_name("this checkpoint verifies nothing; checkpoint verifyx"),
            "this checkpoint verifies nothing; checkpoint verifyx"
        );
        let expected = checkpoint_format::JsonValue::from("see `checkpoint gc` for more");
        let same = checkpoint_format::JsonValue::from("see `ckpt gc` for more");
        let other = checkpoint_format::JsonValue::from("see `ckpt gc` for less");
        assert_eq!(first_mismatch(&expected, &same, "$"), None);
        assert!(first_mismatch(&expected, &other, "$").is_some());
    }

    #[test]
    fn a_long_snippet_is_cut_on_a_character_boundary() {
        // 119 ASCII bytes then a 2-byte character straddling byte 120.
        let text = format!("{}é tail", "a".repeat(118));
        let shown = snippet(&checkpoint_format::JsonValue::from(text.as_str()));
        assert!(shown.ends_with('…'), "{shown}");
        assert!(shown.len() <= 120 + '…'.len_utf8(), "{shown}");
        let short = snippet(&checkpoint_format::JsonValue::from("short"));
        assert_eq!(short, "\"short\"");
    }
}
