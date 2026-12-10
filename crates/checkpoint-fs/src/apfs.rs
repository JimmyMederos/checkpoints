//! Component comparison for a held APFS destination. Keys are comparison
//! data only. Callers retain the original names for manifests and opens.

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};
use std::path::{Component, Path};
use unicode_normalization::UnicodeNormalization;

#[cfg(feature = "test-apfs-key-count")]
thread_local! {
    static COMPARISON_KEYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count all APFS component keys prepared on this thread by a test operation.
#[cfg(feature = "test-apfs-key-count")]
#[doc(hidden)]
pub fn measure_comparison_keys<T>(operation: impl FnOnce() -> T) -> (T, usize) {
    let before = COMPARISON_KEYS.with(std::cell::Cell::get);
    let result = operation();
    let after = COMPARISON_KEYS.with(std::cell::Cell::get);
    (result, after - before)
}

/// The filesystem name in a `statfs` answer.
#[cfg(target_os = "macos")]
pub(crate) fn fstypename(stat: &rustix::fs::StatFs) -> String {
    let bytes: Vec<u8> = stat
        .f_fstypename
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The filesystem name for `path`, read by path (`statfs`) without opening
/// the directory, which needs only search permission on the way there. It
/// only explains a refusal for a directory that cannot be held: it grants
/// nothing, and a held directory's type comes from its own descriptor.
#[cfg(target_os = "macos")]
pub fn filesystem_type_at(path: &Path) -> std::io::Result<String> {
    let stat =
        rustix::io::retry_on_intr(|| rustix::fs::statfs(path)).map_err(std::io::Error::from)?;
    Ok(fstypename(&stat))
}

/// APFS name rules witnessed from a directory handle. An inconclusive case
/// query uses the case-insensitive comparison.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApfsNamePolicy {
    case_sensitive: bool,
}

/// The comparison for restore boundaries on a macOS destination.
#[derive(Clone, Copy)]
pub struct ApfsBoundaryPolicy {
    pub names: ApfsNamePolicy,
    pub fold_destination: bool,
}

pub enum ApfsBoundary {
    Store,
    Floor,
    Metadata(&'static str),
}

impl ApfsBoundaryPolicy {
    pub fn for_destination(probe: Option<ApfsNamePolicy>, names: crate::NameSemantics) -> Self {
        Self {
            names: probe.unwrap_or(ApfsNamePolicy::CONSERVATIVE),
            fold_destination: probe.is_none() && names.folds_boundaries(),
        }
    }

    pub fn strip_prefix<'a>(self, prefix: &Path, path: &'a Path) -> Option<&'a Path> {
        self.names.strip_boundary_prefix(prefix, path).or_else(|| {
            self.fold_destination
                .then(|| crate::ntfs::strip_boundary_prefix_any_case(prefix, path))
                .flatten()
        })
    }

    pub fn protected_metadata_name(self, path: &str) -> Option<&'static str> {
        self.names.protected_metadata_name(path).or_else(|| {
            self.fold_destination
                .then(|| crate::ntfs::protected_metadata_name_any_case(path))
                .flatten()
        })
    }

    pub fn protected_boundary(
        self,
        path: &str,
        store: Option<&str>,
        floors: &[String],
    ) -> Option<ApfsBoundary> {
        let contains = |prefix| {
            self.names.contains(prefix, path)
                || (self.fold_destination && crate::ntfs::prefix_contains_any_case(prefix, path))
        };
        if store.is_some_and(contains) {
            Some(ApfsBoundary::Store)
        } else if floors.iter().any(|floor| contains(floor)) {
            Some(ApfsBoundary::Floor)
        } else {
            self.protected_metadata_name(path)
                .map(ApfsBoundary::Metadata)
        }
    }

    /// Prepare the relative path for repeated boundary comparisons. Equal
    /// keys protect exactly the same paths under both active comparisons.
    pub fn boundary_key(self, path: &str) -> ApfsBoundaryKey {
        ApfsBoundaryKey {
            whole_tree: path.is_empty(),
            components: path
                .split('/')
                .map(|part| self.names.comparison_key(part))
                .collect(),
            destination: self
                .fold_destination
                .then(|| crate::ntfs::fold_for_ntfs(path)),
        }
    }
}

/// Comparison data for a root-relative store or floor boundary and its candidates.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ApfsBoundaryKey {
    whole_tree: bool,
    components: Vec<ApfsNameKey>,
    destination: Option<String>,
}

impl ApfsBoundaryKey {
    /// Test a prepared boundary prefix against a prepared candidate. The
    /// destination fold is a separate whole-prefix comparison.
    pub fn contains(&self, path: &Self) -> bool {
        self.whole_tree
            || path
                .components
                .get(..self.components.len())
                .is_some_and(|head| {
                    self.components
                        .iter()
                        .zip(head)
                        .all(|(a, b)| a.collides_with(b))
                })
            || self
                .destination
                .as_deref()
                .zip(path.destination.as_deref())
                .is_some_and(|(prefix, path)| {
                    path.strip_prefix(prefix)
                        .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
                })
    }
}

/// One or two comparison keys for a validated component. A collision on
/// either corresponding key protects cases where lowercase and uppercase
/// do not map a name the same way. Keep separate indexes for the two keys.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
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
    /// Conservative comparison when the destination's case behavior is unknown.
    pub const CONSERVATIVE: Self = Self {
        case_sensitive: false,
    };

    #[cfg(any(test, target_os = "macos"))]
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
        self.validate_component(name)?;
        Ok(self.comparison_key(name))
    }

    /// Check the original spelling of a destination component.
    pub fn validate_component(self, name: &str) -> Result<(), CheckpointError> {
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
        Ok(())
    }

    /// Compare existing names and patterns without applying the write bound.
    /// These keys are never passed back to the filesystem.
    pub fn comparison_key(self, name: &str) -> ApfsNameKey {
        #[cfg(feature = "test-apfs-key-count")]
        COMPARISON_KEYS.with(|keys| keys.set(keys.get() + 1));

        // Removing an ignorable between two combining marks may change their
        // canonical order, so remove it before doing the final decomposition.
        let decomposed: String = name
            .nfd()
            .filter(|&ch| !default_ignorable(ch))
            .nfd()
            .collect();
        if self.case_sensitive {
            return ApfsNameKey {
                primary: decomposed,
                uppercase: None,
            };
        }
        let lower = decomposed.to_lowercase();
        ApfsNameKey {
            primary: lower.nfd().collect(),
            uppercase: Some(lower.to_uppercase().nfd().collect()),
        }
    }

    pub fn same_component(self, a: &str, b: &str) -> bool {
        a == b
            || self
                .comparison_key(a)
                .collides_with(&self.comparison_key(b))
    }

    /// Does the relative prefix name this path or one of its ancestors?
    pub fn contains(self, prefix: &str, path: &str) -> bool {
        let mut parts = path.split('/');
        prefix.is_empty()
            || prefix
                .split('/')
                .all(|a| parts.next().is_some_and(|b| self.same_component(a, b)))
    }

    /// Strip an absolute boundary prefix component by component. This is a
    /// conservative protection test, not proof of filesystem containment.
    pub fn strip_boundary_prefix<'a>(self, prefix: &Path, path: &'a Path) -> Option<&'a Path> {
        let mut rest = path.components();
        for component in prefix.components() {
            let found = rest.next()?;
            if component == found {
                continue;
            }
            let (Component::Normal(a), Component::Normal(b)) = (component, found) else {
                return None;
            };
            if !self.same_component(a.to_str()?, b.to_str()?) {
                return None;
            }
        }
        Some(rest.as_path())
    }

    pub fn protected_metadata_name(self, rel: &str) -> Option<&'static str> {
        use checkpoint_format::layout::{VCS_METADATA_NAMES, WORKSPACE_MARKER};
        if self.same_component(rel.split('/').next().unwrap_or(""), WORKSPACE_MARKER) {
            return Some(WORKSPACE_MARKER);
        }
        rel.split('/').find_map(|component| {
            VCS_METADATA_NAMES
                .into_iter()
                .find(|name| self.same_component(component, name))
        })
    }
}

/// The widest comparison key any case-folding filesystem a name may reach
/// could apply to one component: canonical decomposition without default
/// ignorables (APFS, ext4/f2fs casefold), full case folding approximated by
/// lowercasing, uppercasing, then lowercasing again (`Straße`/`STRASSE`,
/// `ﬁ`/`fi`, and capital sharp s `ẞ`, which uppercases to itself), NTFS's
/// simple fold on top (Kelvin sign, dotless i), and the Turkic dotted
/// capital I (`İ`, `i̇`) taken as `i`, also with other combining marks
/// between the letter and the dot. Two names with one key MAY open one
/// file somewhere; names with different keys never do on any filesystem
/// this engine knows. Used only to refuse, never to match.
pub fn widest_case_key(name: &str) -> String {
    let decomposed: String = name
        .nfd()
        .filter(|&ch| !default_ignorable(ch))
        .nfd()
        .collect();
    let folded =
        crate::ntfs::fold_for_ntfs(&decomposed.to_lowercase().to_uppercase().to_lowercase());
    let mut out = String::with_capacity(folded.len());
    // Whether the last starter (combining class 0) was `i` or `j`: a dot
    // above that follows it, past any other combining marks, is dropped.
    let mut after_i = false;
    for ch in folded.nfd() {
        if ch == '\u{0307}' && after_i {
            continue;
        }
        if unicode_normalization::char::canonical_combining_class(ch) == 0 {
            after_i = matches!(ch, 'i' | 'j');
        }
        out.push(ch);
    }
    out
}

/// Unicode 17.0 DerivedCoreProperties, Default_Ignorable_Code_Point.
/// https://www.unicode.org/Public/17.0.0/ucd/DerivedCoreProperties.txt
pub(crate) fn default_ignorable(ch: char) -> bool {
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

    #[test]
    fn the_widest_key_pairs_every_fold_a_backing_filesystem_may_apply() {
        for (a, b) in [
            ("README", "readme"),
            ("Stra\u{DF}e", "STRASSE"),
            ("\u{FB01}le", "file"),
            ("\u{130}", "i\u{307}"),
            ("\u{130}", "i"),
            ("\u{131}", "I"),
            ("caf\u{E9}", "cafe\u{301}"),
            ("\u{212A}", "k"),
            ("a\u{200B}b", "ab"),
            ("\u{3A3}\u{391}", "\u{3C3}\u{3B1}"),
            // Capital sharp s uppercases to itself.
            ("STRA\u{1E9E}E", "Stra\u{DF}e"),
            ("STRA\u{1E9E}E", "STRASSE"),
            // A dotted I with another mark between the letter and the dot.
            ("\u{130}\u{323}", "i\u{323}"),
            ("I\u{323}\u{307}", "i\u{323}"),
        ] {
            assert_eq!(widest_case_key(a), widest_case_key(b), "{a:?} {b:?}");
        }
        // Every scalar shares its key with its upper- and lowercase forms
        // (every cased scalar is below U+20000).
        for ch in (0..0x20000_u32).filter_map(char::from_u32) {
            let one = ch.to_string();
            let key = widest_case_key(&one);
            for other in [ch.to_uppercase().to_string(), ch.to_lowercase().to_string()] {
                assert_eq!(key, widest_case_key(&other), "{ch:?} vs {other:?}");
            }
        }
        for (a, b) in [("a", "b"), ("ab", "a"), ("caf\u{E9}", "cafe")] {
            assert_ne!(widest_case_key(a), widest_case_key(b), "{a:?} {b:?}");
        }
    }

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
