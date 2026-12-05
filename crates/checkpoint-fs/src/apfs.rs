//! Component comparison for a held APFS destination. Keys are comparison
//! data only. Callers retain the original names for manifests and opens.

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};
use unicode_normalization::UnicodeNormalization;

/// APFS name rules witnessed from a directory handle. An inconclusive case
/// probe uses the case-insensitive comparison.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApfsNamePolicy {
    case_sensitive: bool,
}

/// One or two comparison keys for a validated component. A collision on
/// either corresponding key protects cases where lowercase and uppercase
/// do not map a name the same way. Keep separate indexes for the two keys.
#[derive(Debug)]
pub struct ApfsNameKey {
    primary: String,
    uppercase: Option<String>,
}

impl ApfsNameKey {
    /// Canonically decomposed, and lowercased on a folding volume.
    pub fn primary(&self) -> &str {
        &self.primary
    }

    /// Additional canonically decomposed uppercase key on folding volumes.
    pub fn uppercase(&self) -> Option<&str> {
        self.uppercase.as_deref()
    }

    /// Whether these keys, computed under the same policy, may name the
    /// same directory entry.
    pub fn collides_with(&self, other: &Self) -> bool {
        self.primary == other.primary
            || self
                .uppercase
                .as_ref()
                .zip(other.uppercase.as_ref())
                .is_some_and(|(left, right)| left == right)
    }
}

impl ApfsNamePolicy {
    pub(crate) fn new(case_sensitive: bool) -> Self {
        Self { case_sensitive }
    }

    /// Does comparison fold case? Unknown case is treated as insensitive.
    pub fn folds_case(self) -> bool {
        !self.case_sensitive
    }

    /// Comparison keys for one component. Validation is about the original
    /// bytes. The decomposed keys may be longer. The 255-byte bound is
    /// deliberately conservative even where the native volume accepts
    /// longer multibyte names.
    pub fn component_key(self, name: &str) -> Result<ApfsNameKey, CheckpointError> {
        let invalid = if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0'])
        {
            Some("expected a single file name")
        } else if name.len() > 255 {
            Some("exceeds the 255-byte component bound")
        } else {
            None
        };
        if let Some(reason) = invalid {
            return Err(refusal(
                "fs/apfs-name-unwritable",
                format!("cannot use APFS component {name:?}: {reason}"),
                JsonObject::from([("name", JsonValue::from(name))]),
            ));
        }

        // Removing an ignorable between two combining marks may change their
        // canonical order, so remove it before doing the final decomposition.
        let decomposed: String = name
            .nfd()
            .filter(|&ch| !default_ignorable(ch))
            .nfd()
            .collect();
        if self.case_sensitive {
            return Ok(ApfsNameKey {
                primary: decomposed,
                uppercase: None,
            });
        }
        let lower = decomposed.to_lowercase();
        Ok(ApfsNameKey {
            primary: lower.nfd().collect(),
            uppercase: Some(lower.to_uppercase().nfd().collect()),
        })
    }
}

/// Unicode 17.0 DerivedCoreProperties, Default_Ignorable_Code_Point.
/// https://www.unicode.org/Public/17.0.0/ucd/DerivedCoreProperties.txt
fn default_ignorable(ch: char) -> bool {
    matches!(ch,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}'..='\u{1160}'
        | '\u{17B4}'..='\u{17B5}' | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{3164}'
        | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF0}'..='\u{FFF8}'
        | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collides(policy: ApfsNamePolicy, a: &str, b: &str) -> bool {
        policy
            .component_key(a)
            .unwrap()
            .collides_with(&policy.component_key(b).unwrap())
    }

    #[test]
    fn canonical_comparison_preserves_case_on_a_proven_sensitive_volume() {
        let sensitive = ApfsNamePolicy::new(true);
        assert!(collides(sensitive, "Café", "Cafe\u{301}"));
        assert!(collides(
            sensitive,
            "한글",
            "\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}"
        ));
        assert!(!collides(sensitive, "CAFÉ", "Café"));
        assert!(!collides(sensitive, "报告", "報告"));
    }

    #[test]
    fn folding_uses_unicode_lowercase_and_uppercase() {
        let insensitive = ApfsNamePolicy::new(false);
        assert!(insensitive.folds_case());
        for (a, b) in [
            ("CAFÉ", "cafe\u{301}"),
            ("Ж", "ж"),
            ("ΟΣ", "οσ"),
            ("Straße", "STRASSE"),
            ("STRAẞE", "STRASSE"),
        ] {
            assert!(collides(insensitive, a, b), "{a:?} and {b:?}");
        }
        assert!(insensitive.component_key("ß").is_ok());
    }

    #[test]
    fn comparison_drops_default_ignorables_without_refusing_the_name() {
        let policy = ApfsNamePolicy::new(true);
        assert!(collides(policy, "a\u{200D}b\u{FE0F}", "ab"));
        assert!(collides(
            policy,
            "a\u{301}\u{034F}\u{327}",
            "a\u{327}\u{301}"
        ));
        assert!(policy.component_key("\u{200D}").is_ok());
    }

    #[test]
    fn the_component_bound_checks_original_bytes() {
        let policy = ApfsNamePolicy::new(false);
        for name in ["é".repeat(128), "e\u{301}".repeat(128)] {
            assert_eq!(
                policy.component_key(&name).unwrap_err().code,
                "fs/apfs-name-unwritable"
            );
        }
        assert!(policy.component_key(&"é".repeat(100)).is_ok());
        assert!(policy.component_key(&"x".repeat(255)).is_ok());
        for path in ["", ".", "..", "a/b", "a\0b"] {
            assert_eq!(
                policy.component_key(path).unwrap_err().code,
                "fs/apfs-name-unwritable"
            );
        }
    }
}
