//! Checkpoint record schema — the pure half of record handling: schema-major
//! policy, derived-key hashing, read-time verification, strict decoding.
//!
//! Store I/O (`RecordStore`, `mint`, serial minting, traversal, the cycle
//! guard over a parent lookup) belongs to the history crate; everything here
//! is a pure function over the record value.

use crate::canonical::{hash_canonical, omit};
use crate::error::{refusal, CheckpointError};
use crate::ids::{ContentHash, RecordId};
use crate::parse::parse_json;
use crate::value::{JsonObject, JsonValue};

pub const SCHEMA_VERSION: &str = "1.0";
pub const SUPPORTED_SCHEMA_MAJOR: i64 = 1;
pub const RESERVED_TIMELINE_ID: &str = "default";
pub const MIN_SERIAL_LENGTH: usize = 8;

/// Keys excluded from the id hash.
pub const DERIVED_KEYS: [&str; 3] = ["id", "short_serial", "integrity"];

/// The schema major of `version`: ECMAScript
/// `Number.parseInt(String(version ?? "").split(".")[0], 10)`,
/// null when that is not an integer. Mirrors ECMAScript `String()` conversion for
/// every JSON shape (so `1`, `["1"]`, `"1.x"`, and `" 1 "` all behave the
/// same as in the engine). Use [`schema_version_major`] to validate a version
/// on disk.
pub fn schema_major(version: Option<&JsonValue>) -> Option<i64> {
    let text = js_string_for_schema(version?);
    let first_segment = text.split('.').next().unwrap_or("");
    js_parse_int(first_segment)
}

/// ECMAScript `String(x)` for JSON values, as far as the schema major can observe it.
fn js_string_for_schema(value: &JsonValue) -> String {
    // `version ?? ""`: a top-level null becomes "" before String().
    match value {
        JsonValue::Null => String::new(),
        other => crate::js::js_string(other),
    }
}

/// ECMAScript `Number.parseInt(s, 10)`: leading whitespace skipped, optional sign,
/// then a maximal run of ASCII digits; NaN (→ `None`) when there are none.
/// Values past i64 saturate — they only need to compare ≠ 1.
fn js_parse_int(s: &str) -> Option<i64> {
    let trimmed = s.trim_start_matches(|c: char| c.is_whitespace());
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digit_run: String = digits.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digit_run.is_empty() {
        return None;
    }
    let magnitude: i64 = digit_run.parse().unwrap_or(i64::MAX);
    Some(if negative { -magnitude } else { magnitude })
}

/// Parse an on-disk `major.minor` version string. Both components must be
/// canonical decimal integers (digits only, no leading zero unless the
/// component is exactly `0`) that fit in an i64, and the major must be
/// positive. Anything else, including `"02.0"`, `"2.00"`, or a major past
/// i64, is malformed rather than a future version.
pub fn schema_version_major(version: &JsonValue) -> Option<i64> {
    let (major, minor) = version.as_str()?.split_once('.')?;
    let canonical = |s: &str| {
        let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let no_leading_zero = s == "0" || !s.starts_with('0');
        if digits && no_leading_zero {
            s.parse::<i64>().ok()
        } else {
            None
        }
    };
    let major = canonical(major)?;
    canonical(minor)?;
    (major > 0).then_some(major)
}

/// Refuse malformed versions as damage and well-formed newer versions as
/// unsupported, before interpreting the record body.
pub fn assert_supported_schema(record: &JsonValue) -> Result<(), CheckpointError> {
    let object = record.as_object();
    let version = object.and_then(|o| o.get("schema_version"));
    let major = version.and_then(schema_version_major);
    let Some(major) = major else {
        return Err(refusal(
            "record/invalid-schema-version",
            if object.is_some() {
                "checkpoint record has a missing or invalid schema_version"
            } else {
                "checkpoint record is not a JSON object"
            },
            JsonObject::from([(
                "schema_version",
                version.cloned().unwrap_or(JsonValue::Null),
            )]),
        ));
    };
    if major > SUPPORTED_SCHEMA_MAJOR {
        let id = object
            .and_then(|o| o.get("id"))
            .and_then(JsonValue::as_str)
            .unwrap_or("?");
        return Err(refusal(
            "record/unknown-schema-major",
            format!(
                "checkpoint {id} carries schema {}; this version of ckpt speaks major {SUPPORTED_SCHEMA_MAJOR} only",
                version.map(js_value_display).unwrap_or_else(|| "?".to_string())
            ),
            JsonObject::from([
                (
                    "id",
                    object
                        .and_then(|o| o.get("id"))
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                ),
                (
                    "schema_version",
                    version.cloned().unwrap_or(JsonValue::Null),
                ),
                (
                    "supported_major",
                    JsonValue::Int(SUPPORTED_SCHEMA_MAJOR),
                ),
            ]),
        ));
    }
    Ok(())
}

/// `id = sha256_hex(canonical_bytes(record − DERIVED_KEYS))`.
pub fn compute_id(record: &JsonObject) -> Result<RecordId, CheckpointError> {
    Ok(RecordId::from_computed(hash_canonical(
        &JsonValue::Object(omit(record, &DERIVED_KEYS)),
    )?))
}

/// `integrity = sha256_hex(canonical_bytes(record − ["integrity"]))` —
/// includes `id` and `short_serial`.
pub fn compute_integrity(record: &JsonObject) -> Result<ContentHash, CheckpointError> {
    Ok(ContentHash::from_computed(hash_canonical(
        &JsonValue::Object(omit(record, &["integrity"])),
    )?))
}

/// `verifyRecord`: both hashes re-derived and compared on read.
pub fn verify_record(record: &JsonObject) -> Result<(), CheckpointError> {
    let id = compute_id(record)?;
    let claimed_id = record.get("id");
    if claimed_id.and_then(JsonValue::as_str) != Some(id.as_str()) {
        return Err(refusal(
            "record/id-mismatch",
            format!(
                "record claims id {} but its content addresses to {id}",
                claimed_id
                    .map(js_value_display)
                    .unwrap_or_else(|| "undefined".to_string())
            ),
            JsonObject::from([
                ("claimed", claimed_id.cloned().unwrap_or(JsonValue::Null)),
                ("actual", JsonValue::from(id.as_str())),
            ]),
        ));
    }
    let integrity = compute_integrity(record)?;
    let claimed_integrity = record.get("integrity");
    if claimed_integrity.and_then(JsonValue::as_str) != Some(integrity.as_str()) {
        return Err(refusal(
            "record/integrity-mismatch",
            format!("record {id} failed its integrity hash"),
            JsonObject::from([
                ("id", JsonValue::from(id.as_str())),
                (
                    "claimed",
                    claimed_integrity.cloned().unwrap_or(JsonValue::Null),
                ),
                ("actual", JsonValue::from(integrity.as_str())),
            ]),
        ));
    }
    Ok(())
}

/// Template-literal rendering of a value (for refusal messages):
/// `${record.id}` interpolates `undefined` for a missing key, `null` as
/// "null", strings raw.
fn js_value_display(value: &JsonValue) -> String {
    match value {
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Int(_)
        | JsonValue::ApiNumber(_)
        | JsonValue::Str(_) => crate::js::js_string(value),
        other => crate::canonical::canonicalize(other).unwrap_or_else(|_| "?".to_string()),
    }
}

/// A checkpoint record that has been strictly decoded and verified: schema
/// major asserted, `id` and `integrity` both re-derived and matched.
/// Field accessors are typed views over the preserved raw object — the raw
/// value stays available because unknown top-level keys are NOT a refusal
/// anywhere in record handling.
#[derive(Debug, Clone)]
pub struct CheckpointRecord {
    value: JsonObject,
}

impl CheckpointRecord {
    pub fn value(&self) -> &JsonObject {
        &self.value
    }

    pub fn id(&self) -> RecordId {
        // Verified by decode_record: present, a string, and equal to the
        // computed content address, which is 64 lowercase hex.
        RecordId::from_computed(self.value.get("id").unwrap().as_str().unwrap().to_string())
    }

    fn str_field(&self, key: &str) -> Option<&str> {
        self.value.get(key).and_then(JsonValue::as_str)
    }

    pub fn schema_version(&self) -> Option<&str> {
        self.str_field("schema_version")
    }

    pub fn project_id(&self) -> Option<&str> {
        self.str_field("project_id")
    }

    pub fn root_id(&self) -> Option<&str> {
        self.str_field("root_id")
    }

    pub fn ts(&self) -> Option<&str> {
        self.str_field("ts")
    }

    pub fn short_serial(&self) -> Option<&str> {
        self.str_field("short_serial")
    }

    pub fn timeline_id(&self) -> Option<&str> {
        self.str_field("timeline_id")
    }

    pub fn producer(&self) -> Option<&JsonObject> {
        self.value.get("producer").and_then(JsonValue::as_object)
    }

    pub fn parents(&self) -> Option<&[JsonValue]> {
        self.value.get("parents").and_then(JsonValue::as_array)
    }

    pub fn lanes(&self) -> Option<&JsonObject> {
        self.value.get("lanes").and_then(JsonValue::as_object)
    }
}

/// Strict record decode: parse, assert the
/// supported schema major, verify both hashes. A malformed document is a
/// typed `json/malformed` refusal (see crate docs).
pub fn decode_record(text: &str) -> Result<CheckpointRecord, CheckpointError> {
    let value = parse_json(text)?;
    assert_supported_schema(&value)?;
    let JsonValue::Object(object) = value else {
        return Err(refusal(
            "record/invalid-schema-version",
            "checkpoint record is not a JSON object",
            JsonObject::new(),
        ));
    };
    verify_record(&object)?;
    Ok(CheckpointRecord { value: object })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mint a record the way `RecordStore.mint` does (minus store I/O):
    /// draft → id → short_serial → integrity.
    fn minted() -> JsonObject {
        let mut draft = JsonObject::from([
            ("schema_version", JsonValue::from(SCHEMA_VERSION)),
            ("project_id", JsonValue::from("proj")),
            ("root_id", JsonValue::from("root")),
            (
                "producer",
                JsonValue::Object(JsonObject::from([
                    ("app", JsonValue::from("checkpoint-cli")),
                    ("version", JsonValue::from("0.1.0")),
                ])),
            ),
            ("ts", JsonValue::from("2026-08-20T00:00:00.000Z")),
            ("parents", JsonValue::Array(vec![])),
            ("timeline_id", JsonValue::from(RESERVED_TIMELINE_ID)),
            ("lanes", JsonValue::Object(JsonObject::new())),
        ]);
        let id = compute_id(&draft).unwrap();
        draft.set("id", JsonValue::from(id.as_str()));
        draft.set(
            "short_serial",
            JsonValue::from(&id.as_str()[..MIN_SERIAL_LENGTH]),
        );
        let integrity = compute_integrity(&draft).unwrap();
        draft.set("integrity", JsonValue::from(integrity.as_str()));
        draft
    }

    #[test]
    fn schema_major_matches_js_parse_int() {
        let major_of = |v: Option<JsonValue>| schema_major(v.as_ref());
        assert_eq!(major_of(Some(JsonValue::from("1.0"))), Some(1));
        assert_eq!(major_of(Some(JsonValue::from("1"))), Some(1));
        assert_eq!(major_of(Some(JsonValue::from("1.x"))), Some(1));
        assert_eq!(major_of(Some(JsonValue::from("1abc"))), Some(1));
        assert_eq!(major_of(Some(JsonValue::from(" 1 "))), Some(1));
        assert_eq!(major_of(Some(JsonValue::Int(1))), Some(1));
        assert_eq!(
            major_of(Some(JsonValue::Int(9_007_199_254_740_993))),
            Some(9_007_199_254_740_993)
        );
        // String([1]) === "1" — the absurd-but-real ECMAScript corner.
        assert_eq!(
            major_of(Some(JsonValue::Array(vec![JsonValue::Int(1)]))),
            Some(1)
        );
        assert_eq!(major_of(Some(JsonValue::from("2.0"))), Some(2));
        assert_eq!(major_of(Some(JsonValue::from("v1"))), None);
        assert_eq!(major_of(Some(JsonValue::from(""))), None);
        assert_eq!(major_of(Some(JsonValue::Null)), None);
        assert_eq!(major_of(None), None);
        assert_eq!(major_of(Some(JsonValue::Bool(true))), None);
        // "0x10" with radix 10 parses as 0.
        assert_eq!(major_of(Some(JsonValue::from("0x10"))), Some(0));
    }

    #[test]
    fn unknown_schema_major_refuses_with_detail() {
        let mut record = minted();
        record.set("schema_version", JsonValue::from("2.0"));
        let err = assert_supported_schema(&JsonValue::Object(record)).unwrap_err();
        assert_eq!(err.code, "record/unknown-schema-major");
        assert_eq!(err.detail.get("supported_major"), Some(&JsonValue::Int(1)));
        assert_eq!(
            err.detail.get("schema_version"),
            Some(&JsonValue::from("2.0"))
        );
    }

    #[test]
    fn minted_record_verifies_and_decodes() {
        let record = minted();
        verify_record(&record).unwrap();
        let text = crate::canonical::canonicalize(&JsonValue::Object(record.clone())).unwrap();
        let decoded = decode_record(&text).unwrap();
        assert_eq!(
            decoded.id().as_str(),
            record.get("id").unwrap().as_str().unwrap()
        );
        assert_eq!(decoded.project_id(), Some("proj"));
        assert_eq!(decoded.timeline_id(), Some("default"));
        assert_eq!(decoded.parents(), Some(&[][..]));
        assert_eq!(
            decoded.producer().unwrap().get("app"),
            Some(&JsonValue::from("checkpoint-cli"))
        );
    }

    #[test]
    fn content_tamper_fails_id_check() {
        let mut record = minted();
        record.set("project_id", JsonValue::from("other"));
        let err = verify_record(&record).unwrap_err();
        assert_eq!(err.code, "record/id-mismatch");
        assert!(err.detail.contains_key("claimed"));
        assert!(err.detail.contains_key("actual"));
    }

    #[test]
    fn derived_key_tamper_fails_integrity_check() {
        // Changing a derived key leaves id intact but breaks integrity —
        // exactly the two-hash split in verifyRecord.
        let mut record = minted();
        record.set("short_serial", JsonValue::from("zzzzzzzz"));
        let err = verify_record(&record).unwrap_err();
        assert_eq!(err.code, "record/integrity-mismatch");
        let mut record = minted();
        record.set("integrity", JsonValue::from("0".repeat(64)));
        assert_eq!(
            verify_record(&record).unwrap_err().code,
            "record/integrity-mismatch"
        );
    }

    #[test]
    fn decode_refuses_malformed_and_unknown_schema() {
        assert_eq!(decode_record("{").unwrap_err().code, "json/malformed");
        assert_eq!(
            decode_record(r#"{"schema_version":"2.0"}"#)
                .unwrap_err()
                .code,
            "record/unknown-schema-major"
        );
        assert_eq!(
            decode_record("[1,2]").unwrap_err().code,
            "record/invalid-schema-version"
        );
    }

    #[test]
    fn derived_keys_exclusion_is_exact() {
        // id must exclude exactly {id, short_serial, integrity} — flipping
        // any other key changes the address; flipping those does not.
        let record = minted();
        let id = compute_id(&record).unwrap();
        let mut renamed = record.clone();
        renamed.set("id", JsonValue::from("f".repeat(64)));
        renamed.set("short_serial", JsonValue::from("ffffffff"));
        renamed.set("integrity", JsonValue::from("e".repeat(64)));
        assert_eq!(compute_id(&renamed).unwrap(), id);
        // integrity excludes ONLY "integrity".
        let integrity = compute_integrity(&record).unwrap();
        let mut tampered = record.clone();
        tampered.set("short_serial", JsonValue::from("ffffffff"));
        assert_ne!(compute_integrity(&tampered).unwrap(), integrity);
    }
}
