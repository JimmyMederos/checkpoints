//! Path selection and ordering for diff answers.
//!
//! These operations form one policy boundary: normalize user selectors to
//! manifest shape, decide exact/subtree membership, and order paths as the
//! JavaScript authority does.

/// UTF-16 code-unit order — the JavaScript string ordering used by diff.
pub(crate) fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Selector text normalized to manifest shape. A bare `.` is the whole tree.
pub(crate) fn normalize_selectors(paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in paths {
        let text = raw.trim().replace('\\', "/");
        let text = text.trim_end_matches('/');
        let normalized = if text == "." || text.is_empty() {
            ""
        } else {
            text
        };
        if !out.iter().any(|existing| existing == normalized) {
            out.push(normalized.to_string());
        }
    }
    out
}

/// The whole-tree selector, an exact match, or a subtree under
/// `<selector>/`. A prefix or substring alone is never a match.
/// MUTANT:selector-matches-by-substring
pub(crate) fn in_selection(selectors: &[String], rel_path: &str) -> bool {
    selectors.iter().any(|selector| {
        selector.is_empty()
            || rel_path == selector
            || rel_path
                .strip_prefix(selector.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

#[cfg(test)]
mod tests {
    use super::{in_selection, normalize_selectors, utf16_cmp};

    #[test]
    fn selector_normalization_table() {
        let table: &[(&[&str], Vec<&str>)] = &[
            (&[], vec![]),
            (&["src/foo.rs"], vec!["src/foo.rs"]),
            (&["src\\foo.rs"], vec!["src/foo.rs"]),
            (&["src/"], vec!["src"]),
            (&["src///"], vec!["src"]),
            (&["."], vec![""]),
            (&["./"], vec![""]),
            (&[""], vec![""]),
            (&["  spaced  "], vec!["spaced"]),
            (&["x", "x"], vec!["x"]),
            (&["a/b", "a\\b"], vec!["a/b"]),
        ];
        for (input, expected) in table {
            let input: Vec<String> = input.iter().map(|s| s.to_string()).collect();
            let got = normalize_selectors(&input);
            let want: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
            assert_eq!(got, want, "selectors {input:?}");
        }
    }

    #[test]
    fn selection_matches_whole_tree_exact_and_subtree_never_substring() {
        let selectors = vec!["src".to_string()];
        assert!(in_selection(&selectors, "src"));
        assert!(in_selection(&selectors, "src/main.rs"));
        assert!(in_selection(&selectors, "src/main.rs.bak"));
        assert!(!in_selection(&selectors, "srcward"));
        assert!(!in_selection(&selectors, "other/src"));
        assert!(in_selection(&[String::new()], "anything/at/all"));
    }

    #[test]
    fn utf16_order_matches_javascript_for_astral_code_points() {
        // JavaScript compares UTF-16 code units. U+10000 begins with D800 and
        // therefore sorts before U+E000; Unicode scalar ordering is opposite.
        assert!(utf16_cmp("\u{10000}", "\u{e000}").is_lt());
    }
}
