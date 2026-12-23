//! Head schema, the name rule, and the filename mapping — the pure half of
//! head handling. Store I/O (`HeadStore`) and graph walks (`divergence`)
//! belong to the history crate.

use crate::error::{refusal, CheckpointError};
use crate::parse::parse_json;
use crate::value::{JsonObject, JsonValue};

pub const DEFAULT_HEAD: &str = "main";

/// Maximum length (in ASCII bytes/characters) of a valid head name.
pub const MAX_HEAD_NAME_LEN: usize = 128;

/// The exact rule string carried in the `head/bad-name` detail.
const NAME_RULE: &str =
    "1-128 chars of [A-Za-z0-9._/-], starting alphanumeric, no '..', no '//', no trailing '/'";

/// `assertHeadName`: `^[A-Za-z0-9][A-Za-z0-9._/-]{0,127}$`, no `//`, no
/// `..`, no trailing `/`.
pub fn assert_head_name(name: &str) -> Result<&str, CheckpointError> {
    let valid_pattern = {
        let mut chars = name.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
            && name.len() <= MAX_HEAD_NAME_LEN
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
    };
    if !valid_pattern || name.contains("//") || name.contains("..") || name.ends_with('/') {
        return Err(refusal(
            "head/bad-name",
            format!("not a usable head name: {}", js_json_quote(name)),
            JsonObject::from([
                ("name", JsonValue::from(name)),
                ("rule", JsonValue::from(NAME_RULE)),
            ]),
        ));
    }
    Ok(name)
}

/// Is `head`, named `name`, the save line of a workspace: by its mark, or by its
/// name, `ws-<16 hex>`? A crash, or `redo`, can leave one without the mark.
pub fn is_workspace_head(name: &str, head: &JsonObject) -> bool {
    let is_hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    let id = name.strip_prefix("ws-").map(str::as_bytes);
    id.is_some_and(|id| id.len() == 16 && id.iter().all(|c| is_hex(*c)))
        || head
            .get("workspace")
            .is_some_and(|id| id.as_str() != Some(""))
}

/// The message renders the name with `JSON.stringify`; a name that
/// failed the pattern can contain anything, so escape it the same way.
fn js_json_quote(s: &str) -> String {
    let mut out = String::new();
    crate::canonical::write_json_string(s, &mut out);
    out
}

/// ECMAScript `encodeURIComponent`: the unreserved set is exactly
/// `A–Z a–z 0–9 - _ . ! ~ * ' ( )`; every other character is UTF-8 encoded
/// and emitted as uppercase `%XX` per byte.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `heads/<encodeURIComponent(name)>.json` — the pinned filename mapping.
/// Asserts the name rule first, like `HeadStore.#pathFor`.
pub fn head_filename(name: &str) -> Result<String, CheckpointError> {
    Ok(format!(
        "{}.json",
        encode_uri_component(assert_head_name(name)?)
    ))
}

/// The one spelling of the
/// head-moved refusal, shared by the store load and the load verb.
/// `expected_tip === actual_tip` passes; anything else refuses. (Tips are
/// `string | null | undefined` in the original object model; here both are
/// `Option<&str>`, with `None` rendered as `null`/`undefined`.)
pub fn assert_tip_unmoved(
    name: &str,
    expected_tip: Option<&str>,
    actual_tip: Option<&str>,
) -> Result<(), CheckpointError> {
    if expected_tip == actual_tip {
        return Ok(());
    }
    let render = |tip: Option<&str>| -> String {
        // String(tip).slice(0, 8)
        let s = tip.unwrap_or("null");
        s.chars().take(8).collect()
    };
    Err(refusal(
        "head/tip-moved",
        format!(
            "\"{name}\" is no longer at {} — it is at {}. Re-read `heads` and choose again.",
            render(expected_tip),
            render(actual_tip)
        ),
        JsonObject::from([
            ("head", JsonValue::from(name)),
            (
                "expected_tip",
                expected_tip.map(JsonValue::from).unwrap_or(JsonValue::Null),
            ),
            (
                "actual_tip",
                actual_tip.map(JsonValue::from).unwrap_or(JsonValue::Null),
            ),
        ]),
    ))
}

/// A decoded head file. The decoder is strict: the name rule is enforced
/// on the path, and the persisted shape is pinned by create/move/promote,
/// so wrong shape refuses `head/bad-shape`. The raw object stays available
/// via [`Head::value`].
#[derive(Debug, Clone, PartialEq)]
pub struct Head {
    pub name: String,
    pub checkpoint_id: String,
    pub promoted: bool,
    pub forked_from: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub previous_checkpoint_id: Option<String>,
    pub last_move_reason: Option<String>,
    value: JsonObject,
}

impl Head {
    /// The raw object as decoded, including any unparsed extra keys.
    pub fn value(&self) -> &JsonObject {
        &self.value
    }
}

fn bad_shape(field: &str, expected: &str) -> CheckpointError {
    refusal(
        "head/bad-shape",
        format!("head field {field:?} must be {expected}"),
        JsonObject::from([
            ("field", JsonValue::from(field)),
            ("expected", JsonValue::from(expected)),
        ]),
    )
}

/// Strict head decode: JSON, object, name passes `assert_head_name`, and
/// every pinned field has its type.
pub fn decode_head(text: &str) -> Result<Head, CheckpointError> {
    let value = parse_json(text)?;
    let Some(object) = value.as_object() else {
        return Err(bad_shape("$", "an object"));
    };
    let required_str = |key: &str| -> Result<String, CheckpointError> {
        object
            .get(key)
            .and_then(JsonValue::as_str)
            .map(str::to_string)
            .ok_or_else(|| bad_shape(key, "a string"))
    };
    let optional_str = |key: &str, nullable: bool| -> Result<Option<String>, CheckpointError> {
        match object.get(key) {
            None => Ok(None),
            Some(JsonValue::Null) if nullable => Ok(None),
            Some(JsonValue::Str(s)) => Ok(Some(s.clone())),
            _ => Err(bad_shape(key, "a string")),
        }
    };
    let name = required_str("name")?;
    assert_head_name(&name)?;
    let promoted = object
        .get("promoted")
        .and_then(JsonValue::as_bool)
        .ok_or_else(|| bad_shape("promoted", "a boolean"))?;
    Ok(Head {
        name,
        checkpoint_id: required_str("checkpoint_id")?,
        promoted,
        forked_from: optional_str("forked_from", true)?,
        created_at: required_str("created_at")?,
        updated_at: required_str("updated_at")?,
        previous_checkpoint_id: optional_str("previous_checkpoint_id", false)?,
        last_move_reason: optional_str("last_move_reason", false)?,
        value: object.clone(),
    })
}

/// Decode `current-head.json` (`{"name", "updated_at"}`) and return the
/// name, like `HeadStore.current()`. Absence of the file is the caller's
/// business (ENOENT vs. other errors is a store-lane distinction).
pub fn decode_current_head(text: &str) -> Result<String, CheckpointError> {
    let file = crate::layout::CURRENT_HEAD_FILE;
    let value = parse_json(text).map_err(|mut err| {
        err.message = format!("{file}: {}", err.message);
        err.detail.set("file", JsonValue::from(file));
        err
    })?;
    value
        .as_object()
        .and_then(|o| o.get("name"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            refusal(
                "head/bad-shape",
                format!("{file}: head field \"name\" must be a string"),
                JsonObject::from([
                    ("file", JsonValue::from(file)),
                    ("field", JsonValue::from("name")),
                    ("expected", JsonValue::from("a string")),
                ]),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head_json() -> String {
        r#"{"name":"main","checkpoint_id":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","promoted":false,"forked_from":null,"created_at":"2026-08-20T00:00:00.000Z","updated_at":"2026-08-20T00:00:00.000Z"}"#.to_string()
    }

    #[test]
    fn a_workspaces_head_is_known_by_its_mark_or_its_name() {
        let none = JsonObject::new();
        let marked = JsonObject::from([("workspace", JsonValue::from("ws-1"))]);
        assert!(is_workspace_head("ws-0123456789abcdef", &none));
        assert!(is_workspace_head("rescue", &marked));
        for name in [
            "main",
            "ws-0123456789abcde",
            "ws-0123456789abcdef0",
            "ws-0123456789ABCDEF",
            "ws-0123456789abcdef-auto",
            "pre-ws-0123456789abcdef-1222",
        ] {
            assert!(!is_workspace_head(name, &none), "{name}");
        }
    }

    #[test]
    fn name_rule_accepts_pinned_shapes() {
        for name in [
            "main",
            "a",
            "A0._/-",
            "a/b/c",
            "release-1.2",
            &"x".repeat(128),
        ] {
            assert_eq!(assert_head_name(name).unwrap(), name);
        }
    }

    #[test]
    fn name_rule_refuses_with_exact_code_and_detail() {
        for name in [
            "",
            "/a",
            ".a",
            "-a",
            "_a",
            "a/",
            "a//b",
            "a..b",
            "..",
            "a b",
            "héllo",
            &"x".repeat(129),
        ] {
            let err = assert_head_name(name).unwrap_err();
            assert_eq!(err.code, "head/bad-name", "input {name:?}");
            assert_eq!(err.detail.get("rule"), Some(&JsonValue::from(NAME_RULE)));
            assert_eq!(err.detail.get("name"), Some(&JsonValue::from(name)));
        }
    }

    #[test]
    fn encode_uri_component_matches_js_unreserved_set() {
        assert_eq!(
            encode_uri_component(
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.!~*'()"
            ),
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.!~*'()"
        );
        assert_eq!(encode_uri_component("a/b c"), "a%2Fb%20c");
        assert_eq!(encode_uri_component("é"), "%C3%A9");
        assert_eq!(encode_uri_component("\u{1F600}"), "%F0%9F%98%80");
        assert_eq!(encode_uri_component("?#&=+%"), "%3F%23%26%3D%2B%25");
    }

    #[test]
    fn head_filename_maps_slash_and_json_suffix() {
        assert_eq!(head_filename("main").unwrap(), "main.json");
        assert_eq!(head_filename("a/b/c").unwrap(), "a%2Fb%2Fc.json");
        assert_eq!(
            head_filename("release-1.2_x").unwrap(),
            "release-1.2_x.json"
        );
        assert_eq!(head_filename("bad name").unwrap_err().code, "head/bad-name");
    }

    #[test]
    fn decodes_a_fresh_head() {
        let head = decode_head(&head_json()).unwrap();
        assert_eq!(head.name, "main");
        assert_eq!(
            head.checkpoint_id,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(!head.promoted);
        assert_eq!(head.forked_from, None);
        assert_eq!(head.previous_checkpoint_id, None);
        assert_eq!(head.last_move_reason, None);
    }

    #[test]
    fn decodes_a_moved_head() {
        let mut text = head_json();
        text.pop();
        text.push_str(r#","previous_checkpoint_id":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","last_move_reason":"move"}"#);
        let head = decode_head(&text).unwrap();
        assert!(head.previous_checkpoint_id.is_some());
        assert_eq!(head.last_move_reason.as_deref(), Some("move"));
    }

    #[test]
    fn decode_refuses_bad_shape_and_bad_name() {
        assert_eq!(decode_head("[1]").unwrap_err().code, "head/bad-shape");
        assert_eq!(
            decode_head(r#"{"name":"bad name"}"#).unwrap_err().code,
            "head/bad-name"
        );
        let mut text = head_json();
        text = text.replace("\"promoted\":false", "\"promoted\":\"yes\"");
        assert_eq!(decode_head(&text).unwrap_err().code, "head/bad-shape");
        assert_eq!(decode_head("{").unwrap_err().code, "json/malformed");
    }

    #[test]
    fn decodes_current_head() {
        assert_eq!(
            decode_current_head(r#"{"name":"main","updated_at":"t"}"#).unwrap(),
            "main"
        );
        let bad_shape = decode_current_head("{}").unwrap_err();
        assert_eq!(bad_shape.code, "head/bad-shape");
        assert!(bad_shape.message.contains("current-head.json"));
        let malformed = decode_current_head("{").unwrap_err();
        assert_eq!(malformed.code, "json/malformed");
        assert!(
            malformed.message.contains("current-head.json"),
            "got: {}",
            malformed.message
        );
        assert_eq!(
            malformed.detail.get("file"),
            Some(&JsonValue::from("current-head.json"))
        );
        // Other json/malformed messages stay unchanged.
        let head_malformed = decode_head("{").unwrap_err();
        assert_eq!(head_malformed.code, "json/malformed");
        assert!(!head_malformed.message.contains("current-head.json"));
    }

    #[test]
    fn tip_unmoved_refusal_matches_js() {
        assert!(assert_tip_unmoved("main", Some("abc"), Some("abc")).is_ok());
        assert!(assert_tip_unmoved("main", None, None).is_ok());
        let err = assert_tip_unmoved(
            "main",
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
        )
        .unwrap_err();
        assert_eq!(err.code, "head/tip-moved");
        assert_eq!(
            err.message,
            "\"main\" is no longer at ba7816bf — it is at e3b0c442. Re-read `heads` and choose again."
        );
        assert_eq!(err.detail.get("head"), Some(&JsonValue::from("main")));
    }
}
