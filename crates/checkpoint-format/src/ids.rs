//! Typed wrappers for the two 64-hex strings the engine moves around:
//! record ids and content hashes. Validation mirrors the two regex guards in
//! the JS engine and preserves their refusal codes:
//! `record/bad-id` (`RecordStore.#pathFor`) and `cas/bad-hash`
//! (`BlobStore.pathFor`).

use std::fmt;
use std::str::FromStr;

use crate::error::{refusal, CheckpointError};
use crate::value::{JsonObject, JsonValue};

/// `^[0-9a-f]{64}$` — the exact regex both JS guards use.
fn is_lower_hex_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

macro_rules! hex64_wrapper {
    ($name:ident, $code:literal, $message:literal, $detail_key:literal) => {
        #[doc = concat!("A validated `^[0-9a-f]{64}$` string; invalid input refuses with `", $code, "`.")]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, CheckpointError> {
                let value = value.into();
                if is_lower_hex_sha256(&value) {
                    Ok($name(value))
                } else {
                    Err(refusal(
                        $code,
                        format!("{}: {}", $message, value),
                        JsonObject::from([($detail_key, JsonValue::from(value))]),
                    ))
                }
            }

            /// Construct from a hash this crate just computed; skips
            /// validation because `sha256_hex` output is 64 lowercase hex by
            /// construction.
            pub(crate) fn from_computed(value: String) -> Self {
                debug_assert!(is_lower_hex_sha256(&value));
                $name(value)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// The first two hex chars — the shard directory name in the
            /// store layout (`records/<hh>/`, `objects/<hh>/`).
            pub fn shard(&self) -> &str {
                &self.0[..2]
            }

            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl FromStr for $name {
            type Err = CheckpointError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                $name::new(s)
            }
        }

        impl From<$name> for JsonValue {
            fn from(value: $name) -> Self {
                JsonValue::Str(value.0)
            }
        }
    };
}

hex64_wrapper!(RecordId, "record/bad-id", "not a checkpoint id", "id");
hex64_wrapper!(
    ContentHash,
    "cas/bad-hash",
    "not a sha256 hex address",
    "hash"
);

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn accepts_64_lowercase_hex() {
        let id = RecordId::new(VALID).unwrap();
        assert_eq!(id.as_str(), VALID);
        assert_eq!(id.shard(), "ba");
        assert!(ContentHash::new(VALID).is_ok());
    }

    #[test]
    fn refuses_everything_else_with_exact_codes() {
        for bad in [
            "",
            "abc",
            &VALID[..63],
            &format!("{VALID}0"),
            &VALID.to_uppercase(),
            &format!("g{}", &VALID[1..]),
            "  ba7816bf",
        ] {
            let err = RecordId::new(bad).unwrap_err();
            assert_eq!(err.code, "record/bad-id", "input {bad:?}");
            let err = ContentHash::new(bad).unwrap_err();
            assert_eq!(err.code, "cas/bad-hash", "input {bad:?}");
            assert_eq!(err.message, format!("not a sha256 hex address: {bad}"));
        }
    }

    #[test]
    fn parses_via_fromstr() {
        let id: RecordId = VALID.parse().unwrap();
        assert_eq!(id.as_str(), VALID);
    }
}
