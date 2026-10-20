//! checkpoint-format — canonical JSON, SHA-256 ids, strict schemas, refusals.
//!
//! Byte-exact port of the frozen JS engine (`packages/checkpoint-engine`,
//! tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`) per
//! `rust-campaign/INTERFACES.md`. Lane D owns this crate. Dependencies per
//! the governing policy (`docs/DEPENDENCY_POLICY.md`): currently
//! only `sha2`; canonical serialization is never delegated.
//!
//! # Decisions this crate pins down
//!
//! - **JSON numbers are doubles at the gate, integers in the model.** The
//!   parser mimics the JS `JSON.parse` → `canonicalize` pipeline: every
//!   number literal parses as an IEEE-754 double (correctly rounded, same
//!   as V8), then must satisfy `Number.isInteger` and
//!   `Number.isSafeInteger` (|n| ≤ 2^53−1). Consequences, each pinned by
//!   oracle tests against node: `1e2`/`5.0`/`-0` are accepted and
//!   canonicalize to `100`/`5`/`0`; `1e400` overflows to Infinity and
//!   refuses `canonical/non-integer`; `9007199254740993` rounds to 2^53 and
//!   refuses `canonical/unsafe-integer` rather than keeping full precision.
//! - **Canonical entities have no float, no undefined.** [`parse_json`]
//!   remains integer-only. [`ApiNumber`] is a finite leaf admitted only by
//!   machine API output and [`parse_plain_json`] for noncanonical GC receipt
//!   rows; every canonical entity encoder still refuses it.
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
//!   the oracle battery settles everything against node).
//! - **Depth bound** (ruling R-8): parser and canonicalizer refuse nesting
//!   past [`parse::MAX_DEPTH`] (1024) — a hostile document refuses, never
//!   stack-overflows, because both are iterative with explicit heap stacks.
//!   1024 sits above the deepest payload demonstrated valid on the JS side
//!   (a manifest at depth ~600; adversarial finding F-5 falsified the
//!   earlier "persisted entities are shallow" premise) and below the
//!   measured V8 `canonicalize` ceiling (~1812 on node v24.19).
//!
//! # Deliberate divergences from the JS (all pinned in INTERFACES.md or
//! forced by Rust's type system; none affect any byte the engine persists)
//!
//! - **Lone surrogates**: `JSON.parse` accepts `"\ud800"` and
//!   `JSON.stringify` re-escapes it. Rust `str` cannot hold a lone
//!   surrogate, and INTERFACES.md pins "decoding JSON containing them is a
//!   refusal, not a lossy conversion" → `json/lone-surrogate`.
//! - **Invalid UTF-8 input**: Node's `readFile(path, "utf8")` lossy-decodes
//!   to U+FFFD before parsing; [`parse::parse_json_bytes`] refuses
//!   (`json/invalid-utf8`) rather than risk a lossy read changing a content
//!   address.
//! - **Refusal detail strings for rejected numbers** are rendered with an
//!   exact ECMAScript `Number::toString` port
//!   ([`parse::js_number_to_string`]), so even `1e21`-style detail values
//!   match the JS byte-for-byte.
//!
//! # Rust-only refusal codes (the JS throws raw SyntaxError/TypeError or
//! returns garbage in these cases; every code the JS itself issues is
//! preserved byte-exact)
//!
//! - `json/malformed` — invalid JSON syntax (JS: raw `SyntaxError`; note
//!   `loadConfig` wraps it into `store/config-unreadable`, which
//!   [`config::decode_config`] reproduces).
//! - `json/too-deep`, `canonical/too-deep` — the depth bound above.
//! - `json/lone-surrogate`, `json/invalid-utf8` — the divergences above.
//! - `head/bad-shape` — a head file that parses but violates the pinned
//!   field types (JS `HeadStore.read` only `JSON.parse`s).
//!
//! # Cross-lane pins (conductor, 2026-08-20)
//!
//! - [`stringify_json`] is the one insertion-order JS `JSON.stringify`
//!   serializer (budget byte-measurement). One escaping table, one owner —
//!   lanes must not duplicate it.
//! - [`parse_plain_json`] / [`stringify_plain_json`] reuse that same grammar
//!   and encoder with the explicit finite-Number policy required by GC
//!   receipts. They are not canonical entity doors.
//! - [`os_code()`] is the one Node-errno-spelling mapping for raw OS errors;
//!   [`ErrorKind::Io`] + [`CheckpointError::io`] model "the JS threw a raw
//!   `Error` here" with the spelling in `code`/`detail.code`, which is what
//!   the INTERFACES.md cannot-tell vocabulary matches on.

#![forbid(unsafe_code)]

pub mod canonical;
pub mod config;
pub mod error;
pub mod heads;
pub mod ids;
pub mod js;
pub mod layout;
mod measure;
pub mod os_code;
pub mod parse;
pub mod records;
pub mod seam;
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
pub use time::{iso_ms_utc, iso_utc_parts, parse_iso_ms_utc};
pub use value::{ApiNumber, JsonObject, JsonValue};
