//! What `git check-attr` cannot say, shared by `ws new` (and recycle) and
//! `ws verify`, so the two read git's attributes alike (H145, H168).
//!
//! `check-attr` prints the states of an attribute (set, unset, unspecified)
//! as the words `set`, `unset` and `unspecified`, and a value spelled the
//! same way identically. So `-text` (binary) and `text=unset` (undecided,
//! which `core.autocrlf=true` converts) both read `unset`, and a filter
//! driver named `unset` reads like no filter. Git's own end-of-line decision
//! for a path is asked of `git ls-files --eol` instead; a filter driver of
//! such a name is a reason not to guess at all.

use std::collections::BTreeMap;

/// The words `git check-attr` uses for an attribute's states.
const STATE_WORDS: [&str; 3] = ["set", "unset", "unspecified"];

/// The name of the filter driver that `key` (a configuration key as git
/// prints it: `filter.<name>.<variable>`, the name in its own case)
/// configures, when that name is one of the state words. `filter=unset`
/// with such a driver runs it on checkout, and `check-attr` cannot tell it
/// from `-filter`.
pub(crate) fn ambiguous_filter_driver(key: &str) -> Option<&'static str> {
    let rest = key
        .get(..7)?
        .eq_ignore_ascii_case("filter.")
        .then(|| &key[7..])?;
    let (name, _variable) = rest.rsplit_once('.')?;
    STATE_WORDS.into_iter().find(|word| *word == name)
}

/// git's end-of-line action from the attributes, per path, as `git ls-files
/// -z --eol` lists it (its `attr/` column, before `core.autocrlf` applies):
/// `-text` (binary), `text`, `text eol=lf`, `text eol=crlf`, `text=auto`,
/// `text=auto eol=lf`, `text=auto eol=crlf`, or empty when the attributes
/// decide nothing. An entry that does not parse is left out, so a caller
/// treats its path as unknown.
pub(crate) fn eol_actions(listing: &[u8]) -> BTreeMap<String, String> {
    let mut actions = BTreeMap::new();
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let text = String::from_utf8_lossy(entry);
        // The columns hold no tab; the path may.
        let Some((columns, path)) = text.split_once('\t') else {
            continue;
        };
        let Some((_, action)) = columns.split_once("attr/") else {
            continue;
        };
        actions.insert(path.to_string(), action.trim_end().to_string());
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_drivers_named_like_a_state_are_found() {
        assert_eq!(
            ambiguous_filter_driver("filter.unset.smudge"),
            Some("unset")
        );
        assert_eq!(ambiguous_filter_driver("filter.set.clean"), Some("set"));
        assert_eq!(
            ambiguous_filter_driver("filter.unspecified.process"),
            Some("unspecified")
        );
        assert_eq!(
            ambiguous_filter_driver("FILTER.unset.smudge"),
            Some("unset")
        );
        // The driver's name keeps its case: `filter=Unset` reads `Unset`.
        assert_eq!(ambiguous_filter_driver("filter.Unset.smudge"), None);
        assert_eq!(ambiguous_filter_driver("filter.lfs.smudge"), None);
        assert_eq!(ambiguous_filter_driver("filter.a.unset.smudge"), None);
        assert_eq!(ambiguous_filter_driver("core.unset"), None);
        assert_eq!(ambiguous_filter_driver("filter"), None);
    }

    #[test]
    fn the_attr_column_is_read_per_path() {
        let listing = b"i/lf    w/      attr/                 \ta.txt\0\
i/lf    w/      attr/-text            \tb c.bin\0\
i/crlf  w/      attr/text eol=lf      \td\tx.txt\0\
broken\0";
        let actions = eol_actions(listing);
        assert_eq!(actions.get("a.txt").map(String::as_str), Some(""));
        assert_eq!(actions.get("b c.bin").map(String::as_str), Some("-text"));
        assert_eq!(
            actions.get("d\tx.txt").map(String::as_str),
            Some("text eol=lf")
        );
        assert_eq!(actions.len(), 3);
    }
}
