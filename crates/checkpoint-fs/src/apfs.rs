//! Conservative component comparison for an APFS destination.
//!
//! APFS preserves the stored spelling but compares canonical equivalents.
//! Its Unicode tables need not match the library's. Admit a deliberately
//! narrow profile: printable ASCII and the tested Latin accents, with at
//! most one admitted combining mark after an ASCII letter. A name outside
//! the profile is unknown, even when normalization would turn it into an
//! admitted spelling. The returned keys are only for comparing names.

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};
use unicode_normalization::UnicodeNormalization;

/// APFS name rules witnessed from a directory handle. An inconclusive case
/// probe folds ASCII case. A volume whose type cannot be shown to be APFS
/// has no admitted keys under this policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApfsNamePolicy {
    known_apfs: bool,
    case_sensitive: bool,
}

impl ApfsNamePolicy {
    pub(crate) fn new(known_apfs: bool, case_sensitive: bool) -> Self {
        Self {
            known_apfs,
            case_sensitive: known_apfs && case_sensitive,
        }
    }

    /// Does comparison fold case? Unknown case is treated as insensitive.
    pub fn folds_case(self) -> bool {
        !self.case_sensitive
    }

    /// A comparison key for one component, or a typed refusal before the
    /// caller can rely on it being a distinct, writable entry.
    pub fn component_key(self, name: &str) -> Result<String, CheckpointError> {
        let error = |code, why| {
            refusal(
                code,
                format!("cannot compare APFS component {name:?}: {why}"),
                JsonObject::from([("name", JsonValue::from(name))]),
            )
        };
        if !self.known_apfs {
            return Err(error(
                "fs/apfs-name-unproven",
                "the held volume was not identified as APFS",
            ));
        }
        if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) {
            return Err(error(
                "fs/apfs-name-unwritable",
                "expected a single file name",
            ));
        }
        // This is a conservative product bound, not a claim that all APFS
        // versions reject every longer multibyte name.
        if name.len() > 255 {
            return Err(error(
                "fs/apfs-name-unwritable",
                "exceeds the supported 255-byte component bound",
            ));
        }

        let mut key = String::with_capacity(name.len());
        let mut pending_accent = false;
        for ch in name.chars() {
            match ch {
                ' '..='~' => {
                    key.push(self.case_key(ch));
                    pending_accent = ch.is_ascii_alphabetic();
                }
                ch if is_admitted_accent(ch) && pending_accent => {
                    key.push(ch);
                    pending_accent = false;
                }
                // Latin-1 precomposed accents are admitted only when their
                // entire canonical decomposition is one proven pair.
                '\u{00C0}'..='\u{00FF}' => {
                    let mut parts = std::iter::once(ch).nfd();
                    match (parts.next(), parts.next(), parts.next()) {
                        (Some(base), Some(accent), None)
                            if base.is_ascii_alphabetic() && is_admitted_accent(accent) =>
                        {
                            key.push(self.case_key(base));
                            key.push(accent);
                            pending_accent = false;
                        }
                        _ => {
                            return Err(error(
                                "fs/apfs-name-unproven",
                                "its Unicode equivalence is outside the supported profile",
                            ))
                        }
                    }
                }
                _ => {
                    return Err(error(
                        "fs/apfs-name-unproven",
                        "its Unicode equivalence is outside the supported profile",
                    ))
                }
            }
        }
        // Include decomposed byte length so the admission decision does
        // not depend on which of the two spellings was supplied.
        if key.len() > 255 {
            return Err(error(
                "fs/apfs-name-unwritable",
                "exceeds the supported 255-byte component bound after decomposition",
            ));
        }
        Ok(key)
    }

    fn case_key(self, ch: char) -> char {
        if self.folds_case() {
            ch.to_ascii_lowercase()
        } else {
            ch
        }
    }
}

fn is_admitted_accent(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{0303}' | '\u{0308}' | '\u{030A}' | '\u{0327}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_preserves_case_on_a_proven_sensitive_volume() {
        let sensitive = ApfsNamePolicy::new(true, true);
        assert_eq!(
            sensitive.component_key("Café").unwrap(),
            sensitive.component_key("Cafe\u{301}").unwrap()
        );
        assert_ne!(
            sensitive.component_key("CAFÉ").unwrap(),
            sensitive.component_key("Café").unwrap()
        );
    }

    #[test]
    fn uncertain_case_folds_ascii_and_proven_accents() {
        let unknown = ApfsNamePolicy::new(true, false);
        assert!(unknown.folds_case());
        assert_eq!(
            unknown.component_key("CAFÉ").unwrap(),
            unknown.component_key("cafe\u{301}").unwrap()
        );
        assert!(ApfsNamePolicy::new(false, true).folds_case());
    }

    #[test]
    fn a_name_outside_the_profile_has_no_comparison_key() {
        let policy = ApfsNamePolicy::new(true, false);
        for name in ["\u{212a}", "ß", "\u{200d}", "e\u{301}\u{300}"] {
            assert_eq!(
                policy.component_key(name).unwrap_err().code,
                "fs/apfs-name-unproven"
            );
        }
        assert_eq!(
            ApfsNamePolicy::new(false, false)
                .component_key("plain")
                .unwrap_err()
                .code,
            "fs/apfs-name-unproven"
        );
    }

    #[test]
    fn the_component_bound_refuses_long_unicode_in_both_spellings() {
        let policy = ApfsNamePolicy::new(true, false);
        for name in ["é".repeat(128), "e\u{301}".repeat(128)] {
            assert_eq!(
                policy.component_key(&name).unwrap_err().code,
                "fs/apfs-name-unwritable"
            );
        }
        assert!(policy.component_key(&"x".repeat(255)).is_ok());
        for path in ["", ".", "..", "a/b", "a\0b"] {
            assert_eq!(
                policy.component_key(path).unwrap_err().code,
                "fs/apfs-name-unwritable"
            );
        }
    }
}
