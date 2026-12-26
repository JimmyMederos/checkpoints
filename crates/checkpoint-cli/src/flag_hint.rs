//! The hint a `cli/unknown-flag` refusal carries: the closest flag the command
//! takes, when one is close enough to be the likely meaning, and where its
//! options are listed.

use crate::args::ParsedArgs;

/// Flags another tool spells differently, mapped to the flag that does that
/// job here. Offered only to a command that takes the target.
const SYNONYMS: &[(&str, &str)] = &[("base", "rev")];

/// Flags never offered as a guess, however close: each confirms a deletion or
/// an overwrite, skips or overrides a safety check or refusal, widens what a
/// command acts on, or runs something privileged (or, `--stale` on
/// `ws list`, is a placeholder that refuses). A hint must not walk anyone
/// across a gate: `--res` is not `--yes`, `--about` is not `--abort`. The
/// refusal still points to the command's options.
const NEVER_SUGGESTED: &[&str] = &[
    "yes",
    "handoff",
    "force",
    "abort",
    "abandon",
    "continue",
    "escalate",
    "confirm-unusual",
    "accept-different-root",
    "allow-unchanged",
    "keep-branch",
    "load",
    "files-only",
    "recycle",
    "recycle-from",
    "no-sync",
    "sudo-scan",
    "stale",
    "move-back",
    "purge-only",
    "repack",
    "undo",
];

/// The command whose page lists the flags (`save`, `ws list`); `None` for a
/// bare `ws`.
pub(crate) fn command_name(parsed: &ParsedArgs) -> Option<String> {
    if parsed.command == "ws" {
        parsed.positional.first().map(|sub| format!("ws {sub}"))
    } else {
        Some(parsed.command.clone())
    }
}

/// The hint for `--typed`, refused by `command`, which takes `known`.
pub(crate) fn hint(typed: &str, known: &[String], command: &str) -> String {
    // Naming `--help` keeps the renderer from adding a second pointer.
    let list = format!("`ckpt {command} --help` lists its options");
    match closest(typed, known.iter().map(String::as_str)) {
        Some(flag) => format!("did you mean --{flag}? ({list})"),
        None => list,
    }
}

/// The one flag in `known` that `typed` most likely meant: a known synonym,
/// the same name but for dashes, underscores and case, or the single nearest
/// name within one edit per three typed characters (at least one): `--revv`
/// is `--rev`, but `--stale` is not taken for `--store`. A tie suggests
/// nothing; a flag listed twice is one flag; [`NEVER_SUGGESTED`] flags are
/// never the answer.
pub(crate) fn closest<'a>(
    typed: &str,
    known: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let mut known: Vec<&str> = known
        .into_iter()
        .filter(|flag| !NEVER_SUGGESTED.contains(flag))
        .collect();
    // The common flags can also be on a command's own list.
    let mut seen = std::collections::HashSet::new();
    known.retain(|flag| seen.insert(*flag));
    let lower = typed.to_ascii_lowercase();
    if let Some((_, target)) = SYNONYMS.iter().find(|(from, _)| *from == lower) {
        if let Some(flag) = known.iter().copied().find(|flag| flag == target) {
            return Some(flag);
        }
    }
    let squash = |s: &str| s.replace(['-', '_'], "").to_ascii_lowercase();
    if let Some(flag) = known
        .iter()
        .copied()
        .find(|flag| squash(flag) == squash(typed))
    {
        return Some(flag);
    }
    let limit = (lower.chars().count() / 3).max(1);
    let mut best: Option<(usize, &str)> = None;
    let mut tied = false;
    for flag in known {
        let distance = edit_distance(&lower, flag);
        match best {
            Some((d, _)) if distance > d => {}
            Some((d, _)) if distance == d => tied = true,
            _ => {
                best = Some((distance, flag));
                tied = false;
            }
        }
    }
    match best {
        Some((distance, flag)) if distance <= limit && !tied => Some(flag),
        _ => None,
    }
}

/// Edits (insert, delete, substitute, swap two neighbours) from `a` to `b`.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    // d[i][j]: distance between the first i of a and the first j of b.
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }
    d[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS_NEW: &[&str] = &[
        "store",
        "json",
        "help",
        "rev",
        "branch",
        "detach",
        "path",
        "sync",
        "no-sync",
        "threads",
        "dry-run",
        "recycle",
        "recycle-from",
        "no-fallback",
        "sudo-scan",
        "continue",
        "abandon",
    ];

    #[test]
    fn close_names_and_synonyms_are_suggested() {
        for (typed, want) in [
            ("base", "rev"),
            ("revv", "rev"),
            ("dryrun", "dry-run"),
            ("dry_run", "dry-run"),
            ("Dry-Run", "dry-run"),
            ("detatch", "detach"),
            ("thread", "threads"),
            ("brnach", "branch"),
        ] {
            assert_eq!(
                closest(typed, WS_NEW.iter().copied()),
                Some(want),
                "{typed}"
            );
        }
    }

    #[test]
    fn far_or_tied_names_suggest_nothing() {
        for typed in ["zzz", "force", "all", "verbose", "base-ref", "s", "stale"] {
            assert_eq!(closest(typed, WS_NEW.iter().copied()), None, "{typed}");
        }
        // `--base` means `--rev` only where `--rev` exists.
        assert_eq!(closest("base", ["json", "yes"]), None);
        // One edit from both: no guess.
        assert_eq!(closest("ab", ["aa", "bb"]), None);
    }

    #[test]
    fn a_flag_listed_twice_is_not_a_tie() {
        let save = ["store", "json", "help", "store", "message"];
        assert_eq!(closest("stor", save), Some("store"));
    }

    #[test]
    fn gates_are_never_guessed() {
        for (typed, known) in [
            ("res", &["yes", "dry-run", "json"][..]),
            ("source", &["force", "json"]),
            ("about", &["abort", "continue", "dry-run"]),
            ("purge-all", &["purge-only", "stale", "yes"]),
            ("accept-default-root", &["accept-different-root", "yes"]),
            ("confirm-unusal", &["confirm-unusual"]),
            ("recyle", &["recycle", "recycle-from"]),
            ("stal", &["stale", "status"]),
            ("YES", &["yes"]),
            ("load", &["load"]),
        ] {
            assert_eq!(closest(typed, known.iter().copied()), None, "{typed}");
        }
        // Every name on the list is a real flag, so the list cannot rot.
        let all: Vec<&str> = crate::args::TAKES_VALUE
            .iter()
            .chain(crate::args::BOOLEAN_FLAGS.iter())
            .copied()
            .collect();
        for flag in NEVER_SUGGESTED {
            assert!(all.contains(flag), "{flag}");
        }
    }

    #[test]
    fn the_hint_names_the_page_either_way() {
        let known: Vec<String> = WS_NEW.iter().map(|f| f.to_string()).collect();
        assert_eq!(
            hint("base", &known, "ws new"),
            "did you mean --rev? (`ckpt ws new --help` lists its options)"
        );
        assert_eq!(
            hint("zzz", &known, "ws new"),
            "`ckpt ws new --help` lists its options"
        );
    }

    #[test]
    fn edit_distance_counts_a_swap_as_one() {
        assert_eq!(edit_distance("rev", "rev"), 0);
        assert_eq!(edit_distance("rve", "rev"), 1);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }
}
