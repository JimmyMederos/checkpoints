//! Capture-consistent ignore checks for the restore planner.

use std::collections::HashMap;

use checkpoint_capture::IgnoreSet;

/// True if `rel_path` itself or any ancestor directory prefix matches
/// `matches_one`, checked top-down in the same order the capture walker
/// prunes ignored directories before descending into them.
pub(crate) fn path_or_ancestor_matches<'a>(
    rel_path: &'a str,
    dir_cache: &mut HashMap<&'a str, bool>,
    mut matches_one: impl FnMut(&str) -> bool,
) -> bool {
    for (at, _) in rel_path.match_indices('/') {
        if at == 0 {
            continue;
        }
        let dir = &rel_path[..at];
        let ignored = *dir_cache.entry(dir).or_insert_with(|| matches_one(dir));
        if ignored {
            return true;
        }
    }
    matches_one(rel_path)
}

/// True if the capture walker would skip `rel_path` under `ignore` — either
/// because an ancestor directory is pruned or because `rel_path` itself
/// matches.
pub(crate) fn is_pruned_or_ignored<'a>(
    rel_path: &'a str,
    ignore: &IgnoreSet,
    dir_cache: &mut HashMap<&'a str, bool>,
) -> bool {
    if ignore.patterns().is_empty() {
        return false;
    }
    path_or_ancestor_matches(rel_path, dir_cache, |candidate| {
        checkpoint_capture::is_ignored(candidate, ignore)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruned_ancestor_protects_descendants_independently_of_full_path_match() {
        // Simulate a matcher that only recognises the directory itself and
        // fails to match descendants (the historical non-dotAll bug). The
        // planner backstop must still protect every descendant beneath it.
        let mut cache = HashMap::new();
        let mut queried = Vec::new();
        let mut match_only_dirs = |candidate: &str| {
            queried.push(candidate.to_string());
            matches!(candidate, "secret" | "outer/nested")
        };

        assert!(path_or_ancestor_matches(
            "secret/a\nb",
            &mut cache,
            &mut match_only_dirs
        ));
        assert!(path_or_ancestor_matches(
            "secret/sub/deep\u{2028}file",
            &mut cache,
            &mut match_only_dirs
        ));
        assert!(path_or_ancestor_matches(
            "outer/nested/child\r\u{2029}x",
            &mut cache,
            &mut match_only_dirs
        ));
        assert!(!path_or_ancestor_matches(
            "secretive/a\nb",
            &mut cache,
            &mut match_only_dirs
        ));
        assert!(!path_or_ancestor_matches(
            "outer/other/file",
            &mut cache,
            &mut match_only_dirs
        ));

        // Ancestor decisions are cached across paths: `"secret"` and `"outer"`
        // are each evaluated once, and `"secret/sub"` is never queried once
        // `"secret"` is known to be pruned.
        assert_eq!(queried.iter().filter(|p| p.as_str() == "secret").count(), 1);
        assert_eq!(queried.iter().filter(|p| p.as_str() == "outer").count(), 1);
        assert!(!queried.iter().any(|p| p == "secret/sub"));
        assert!(!queried.iter().any(|p| p == "secret/a\nb"));
    }
}
