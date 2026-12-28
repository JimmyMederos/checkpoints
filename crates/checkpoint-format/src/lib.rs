//! checkpoint-format — canonical JSON, SHA-256 ids, strict schemas, refusals.
//!
//! The on-disk format is defined in terms of ECMAScript JSON semantics
//! (number parsing and printing, string escaping, UTF-16 key order), and this
//! crate reproduces them byte for byte. Dependencies per
//! the policy (`docs/DEPENDENCY_POLICY.md`): currently
//! `sha2` and the content-hashing backend; canonical serialization is never delegated.
//!
//! # Decisions this crate pins down
//!
//! - **JSON numbers are doubles at the gate, integers in the model.** The
//!   parser follows the ECMAScript `JSON.parse` → canonicalize pipeline: every
//!   number literal parses as an IEEE-754 double (correctly rounded, same
//!   as V8), then must satisfy `Number.isInteger` and
//!   `Number.isSafeInteger` (|n| ≤ 2^53−1). Consequences, each pinned by
//!   the parser tests: `1e2`/`5.0`/`-0` are accepted and
//!   canonicalize to `100`/`5`/`0`; `1e400` overflows to Infinity and
//!   refuses `canonical/non-integer`; `9007199254740993` rounds to 2^53 and
//!   refuses `canonical/unsafe-integer` rather than keeping full precision.
//! - **Canonical entities have no float, no undefined.** [`parse_json`]
//!   remains integer-only. [`ApiNumber`] is a finite leaf admitted only by
//!   machine API output and [`parse_plain_json`] for noncanonical input
//!   such as GC receipts and tool events. Canonical encoders refuse it.
//!   `canonical/non-integer` is raised by the parser instead of the
//!   canonicalizer (same code, message, and detail, at the same point in the
//!   read pipeline); `canonical/undefined` and
//!   `canonical/unsupported-type` are unrepresentable. A hand-built
//!   `JsonValue::Int` outside the safe range is still refused by
//!   `canonicalize` (`canonical/unsafe-integer`).
//! - **Key order is UTF-16 code-unit order**, not byte order (they differ
//!   only when an astral key competes with a BMP key ≥ U+E000; the
//!   `"é" vs "z"` pair does NOT distinguish them — byte order and UTF-16
//!   order agree there. The distinguishing test uses `😀` vs U+E000, and
//!   key-order tests pin this boundary).
//! - **Depth bound**: parser and canonicalizer refuse nesting
//!   past [`parse::MAX_DEPTH`] (1024) — a hostile document refuses, never
//!   stack-overflows, because both are iterative with explicit heap stacks.
//!   1024 sits above the deepest payload known to be valid (a manifest at
//!   depth ~600; it falsified the earlier "persisted entities are shallow"
//!   premise) and below the measured V8 `canonicalize` ceiling (~1812 on
//!   node v24.19), so every accepted payload still round-trips through an
//!   ECMAScript implementation.
//!
//! # Deliberate differences from ECMAScript `JSON.parse` (forced by Rust's
//! type system or by the safety rules; none affect any byte the engine
//! persists)
//!
//! - **Lone surrogates**: `JSON.parse` accepts `"\ud800"` and
//!   `JSON.stringify` re-escapes it. Rust `str` cannot hold a lone
//!   surrogate, and decoding JSON containing them is a
//!   refusal, not a lossy conversion → `json/lone-surrogate`.
//! - **Invalid UTF-8 input**: a lossy read would decode
//!   to U+FFFD before parsing; [`parse::parse_json_bytes`] refuses
//!   (`json/invalid-utf8`) rather than risk a lossy read changing a content
//!   address.
//! - **Refusal detail strings for rejected numbers** are rendered with an
//!   exact ECMAScript `Number::toString` port
//!   ([`parse::js_number_to_string`]), so even `1e21`-style detail values
//!   match ECMAScript byte-for-byte.
//!
//! # Refusal codes for conditions an ECMAScript host would not name
//!
//! - `json/malformed` — invalid JSON syntax (a raw `SyntaxError` in
//!   ECMAScript; a store config wraps it into `store/config-unreadable`,
//!   which [`config::decode_config`] reproduces).
//! - `json/too-deep`, `canonical/too-deep` — the depth bound above.
//! - `json/lone-surrogate`, `json/invalid-utf8` — the differences above.
//! - `head/bad-shape` — a head file that parses but violates the pinned
//!   field types.
//!
//! # Shared serializers and mappings
//!
//! - [`stringify_json`] is the one insertion-order `JSON.stringify`
//!   serializer (budget byte-measurement). One escaping table, one owner —
//!   other crates must not duplicate it.
//! - [`parse_plain_json`] / [`stringify_plain_json`] reuse that same grammar
//!   and encoder with the explicit finite-Number policy required by GC
//!   receipts. They are not canonical entity doors.
//! - [`os_code()`] is the one errno-spelling mapping for raw OS errors;
//!   [`ErrorKind::Io`] + [`CheckpointError::io`] carry the spelling in
//!   `code`/`detail.code`, which is what the cannot-tell vocabulary
//!   (`docs/STORE-FORMAT.md` §7.1) matches on.

#![forbid(unsafe_code)]

pub mod canonical;
pub mod config;
pub mod error;
pub mod files_list;
pub mod heads;
pub mod ids;
pub mod js;
pub mod late_warnings;
pub mod layout;
mod measure;
pub mod os_code;
pub mod parse;
pub mod records;
pub mod seam;
mod sha256;
mod time;
pub mod value;

pub use canonical::{
    canonical_bytes, canonicalize, hash_canonical, omit, sha256_hex, stringify_json,
};
pub use canonical::{stringify_api_json, stringify_plain_json};
pub use config::{assert_store_ownership, decode_config, stamp_config, StoreConfig};
pub use error::{CheckpointError, ErrorKind};
pub use heads::{
    assert_head_name, assert_tip_unmoved, decode_head, encode_uri_component, head_filename, Head,
    MAX_HEAD_NAME_LEN,
};
pub use ids::{ContentHash, RecordId};
pub use js::{
    js_field, js_scalar_strict_eq, js_strict_eq, js_string, js_string_or_undefined,
    js_string_via_number, js_truthy, js_truthy_or_undefined,
};
pub use layout::{layout, StorePaths};
pub use measure::exact_bytes;
pub use os_code::os_code;
pub use parse::parse_plain_json;
pub use parse::{parse_json, parse_json_bytes};
pub use records::{
    assert_supported_schema, compute_id, compute_integrity, decode_record, schema_major,
    verify_record, CheckpointRecord,
};
pub use sha256::Sha256;
pub use time::{iso_ms_utc, iso_utc_parts, parse_iso_ms_utc};
pub use value::{ApiNumber, JsonObject, JsonValue};

/// Quote an argument for the shell a person pastes a printed command into: a
/// POSIX shell, and on Windows PowerShell. Never for `cmd.exe`: it has no
/// quoting that takes every path, and ignores single quotes, so that what
/// follows an `&` in a path runs as a command (docs/CLI.md).
pub fn shell_quote(text: &str) -> String {
    if cfg!(windows) {
        powershell_quote(text)
    } else {
        posix_quote(text)
    }
}

/// Quote an argument for a POSIX shell.
pub fn posix_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Quote an argument for PowerShell: nothing is special between single quotes
/// but a single quote, written twice. The typographic ones count as such too.
pub fn powershell_quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod quote_tests {
    use super::*;

    #[test]
    fn a_quote_ends_neither_shells_argument() {
        assert_eq!(posix_quote("O'Brien x"), r"'O'\''Brien x'");
        assert_eq!(powershell_quote("O'Brien x"), "'O''Brien x'");
        assert_eq!(
            powershell_quote("O\u{2019}B $x`"),
            "'O\u{2019}\u{2019}B $x`'"
        );
        let here = shell_quote("a'b");
        assert_eq!(here, if cfg!(windows) { "'a''b'" } else { r"'a'\''b'" });
    }
}
