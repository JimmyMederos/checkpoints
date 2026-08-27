//! `.secodeignore` — parse + match semantics ported EXACTLY from the frozen
//! JS (`packages/checkpoint-engine/src/files-lane.mjs:26-137`). This is NOT
//! gitignore and deliberately smaller:
//!
//! - a leading `/` anchors the pattern to the capture root;
//! - a trailing `/` means the thing AND everything beneath it — and because
//!   the JS folds this into an `(?:/.*)?` tail, `build` and `build/` are the
//!   SAME pattern here (`files-lane.mjs:125-130`);
//! - `*` matches within one segment, `**` matches across segments
//!   (including mid-segment: `a**b` → `a.*b`, which can span `/`);
//! - there is NO negation: a leading `!` is an ordinary literal character.
//!   A pattern like `!.git/config` can therefore only ever match paths that
//!   literally contain a `!…` segment — it cannot pull an ignored path back
//!   into a capture. (Boundary protection does not rely on this; see
//!   [`crate::walk`] for the boundary-before-ignore precedence.)
//!
//! The matcher below reproduces the JS regex construction
//! (`files-lane.mjs:104-132`) without pulling in a regex engine: the
//! generated grammar is only literals, `[^/]*`, `.*` and `/`, so a small
//! NFA over parsed tokens is exact and polynomially bounded.

use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, RootedDir};

use checkpoint_format::CheckpointError;

/// The one ignore file this lane reads (`IGNORE_FILE`,
/// `files-lane.mjs:26`). Never gitignore, never a global config.
pub const IGNORE_FILE: &str = ".secodeignore";

/// An ignore set: where it came from and its patterns. `source` is
/// `Some(IGNORE_FILE)` when read from the root and whatever the caller
/// supplied otherwise; `None` + empty patterns is "no ignore file", which is
/// a real absence, never a silent empty set (`files-lane.mjs:84-93`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoreSet {
    pub source: Option<String>,
    pub patterns: Vec<String>,
}

impl IgnoreSet {
    /// The `{source: null, patterns: []}` shape JS returns when the root has
    /// no `.secodeignore`.
    pub fn none() -> Self {
        IgnoreSet {
            source: None,
            patterns: Vec::new(),
        }
    }

    /// A set parsed from a `.secodeignore` body.
    pub fn from_text(text: &str) -> Self {
        IgnoreSet {
            source: Some(IGNORE_FILE.to_string()),
            patterns: parse_ignore(text),
        }
    }

    /// A caller-supplied set (the JS `captureFiles({ignore})` parameter).
    pub fn explicit(source: Option<String>, patterns: Vec<String>) -> Self {
        IgnoreSet { source, patterns }
    }
}

/// Parse an ignore-file body into patterns (`parseIgnore`,
/// `files-lane.mjs:76-81`): lines split on `\r?\n`, each trimmed; blank
/// lines and `#` comments dropped. No other magic — in particular `!` has no
/// meaning here.
pub fn parse_ignore(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Read the ignore file at a rooted authority, or an empty set when absent
/// (`readIgnore`, `files-lane.mjs:84-93`). ENOENT is a real absence
/// ([`IgnoreSet::none`]); every OTHER error propagates typed rather than
/// silently restoring an empty ignore set. The read runs under an explicit
/// 1 MiB budget (`fs/budget-exceeded` on breach) — Rust hardening the JS's
/// unbounded `readFile` lacks; a megabyte of ignore file is pathological.
/// Invalid UTF-8 decodes lossily, exactly what Node's utf8 `readFile` does
/// with replacement characters.
pub fn read_ignore<D: DirHandle>(root: &RootedDir<D>) -> Result<IgnoreSet, CheckpointError> {
    const IGNORE_BUDGET: ByteBudget = ByteBudget::custom("files-ignore", 1024 * 1024);
    match root.read_file_bounded(IGNORE_FILE, IGNORE_BUDGET)? {
        None => Ok(IgnoreSet::none()),
        Some(bytes) => Ok(IgnoreSet::from_text(&String::from_utf8_lossy(&bytes))),
    }
}

/// Does a repo-relative POSIX path match one ignore pattern? The exact port
/// of `ignoreMatches` (`files-lane.mjs:104-132`); see the module docs for
/// the semantics.
pub fn ignore_matches(rel_path: &str, pattern: &str) -> bool {
    let anchored = pattern.starts_with('/');
    // One leading `/` and one trailing `/` stripped, each AT MOST once —
    // `replace(/^\//u)` / `replace(/\/$/u)` semantics, not `trim_matches`.
    let body = pattern.strip_prefix('/').unwrap_or(pattern);
    let body = body.strip_suffix('/').unwrap_or(body);
    if body.is_empty() {
        return false;
    }

    let tokens = compile_body(body);
    let subject: Vec<char> = rel_path.chars().collect();
    // Every literal consumes one character. This also makes the operational
    // bound explicit: after star-run canonicalization, any viable token
    // stream has at most two wildcards between at most `subject.len()`
    // literals, independent of the accepted ignore-file byte ceiling.
    if tokens
        .iter()
        .filter(|token| matches!(token, Tok::Lit(_)))
        .count()
        > subject.len()
    {
        return false;
    }
    // Unanchored patterns get the `(?:.*/)?` prefix: they may start after any
    // `/`. Anchored ones must match from the root.
    let start_offsets: Vec<usize> = if anchored {
        vec![0]
    } else {
        // The frozen prefix is `(?:.*/)?`, and JavaScript `.` without
        // dotAll cannot cross any of its four line terminators.
        (0..=subject.len())
            .take_while(|&j| j == 0 || !is_line_terminator(subject[j - 1]))
            .filter(|&j| j == 0 || subject[j - 1] == '/')
            .collect()
    };
    // The union of all legal starts is one NFA initial state. Running a
    // separate NFA per segment would add an unnecessary path-length factor.
    for end in match_ends(&tokens, &subject, &start_offsets) {
        // `(?:/.*)?`: every match covers the named thing and everything
        // below it, so it may stop only at the end or a segment boundary.
        if end == subject.len()
            || (subject[end] == '/' && subject[end + 1..].iter().all(|&c| !is_line_terminator(c)))
        {
            return true;
        }
    }
    false
}

/// Is this path covered by the given ignore set? (`isIgnored`,
/// `files-lane.mjs:135-137`.)
pub fn is_ignored(rel_path: &str, ignore: &IgnoreSet) -> bool {
    ignore
        .patterns
        .iter()
        .any(|pattern| ignore_matches(rel_path, pattern))
}

/// Does a selector name this manifest path? `""` is the whole root; a
/// selector otherwise matches itself or a subtree separated by `/`.
pub fn in_selection(selectors: &[String], rel_path: &str) -> bool {
    selectors.iter().any(|selector| {
        selector.is_empty()
            || rel_path == selector
            || rel_path
                .strip_prefix(selector.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Lit(char),
    Star,
    Globstar,
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn compile_body(body: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '*' {
            let mut run = 1usize;
            while chars.peek() == Some(&'*') {
                chars.next();
                run += 1;
            }
            if run == 1 {
                toks.push(Tok::Star);
            } else {
                // JS tokenizes pairs as `.*`; adjacent `.*` pieces are
                // identical to one. An odd run leaves one final `[^/]*`,
                // whose line-terminator behavior remains significant.
                toks.push(Tok::Globstar);
                if run % 2 == 1 {
                    toks.push(Tok::Star);
                }
            }
        } else {
            toks.push(Tok::Lit(c));
        }
    }
    toks
}

fn match_ends(toks: &[Tok], text: &[char], starts: &[usize]) -> Vec<usize> {
    let len = text.len();
    let mut current = vec![false; len + 1];
    for &start in starts {
        current[start] = true;
    }
    for token in toks {
        let mut next = vec![false; len + 1];
        match token {
            Tok::Lit(want) => {
                for (index, &reachable) in current.iter().enumerate().take(len) {
                    if reachable && text[index] == *want {
                        next[index + 1] = true;
                    }
                }
            }
            Tok::Star | Tok::Globstar => {
                let blocked = |c: char| match token {
                    Tok::Star => c == '/',
                    Tok::Globstar => is_line_terminator(c),
                    Tok::Lit(_) => unreachable!(),
                };
                let mut open = false;
                for index in 0..=len {
                    if current[index] {
                        open = true;
                    }
                    if open {
                        next[index] = true;
                    }
                    if index < len && blocked(text[index]) {
                        open = false;
                    }
                }
            }
        }
        current = next;
        if !current.iter().any(|&reachable| reachable) {
            break;
        }
    }
    current
        .iter()
        .enumerate()
        .filter_map(|(index, &reachable)| reachable.then_some(index))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Table test: (pattern, path, expected). Every row mirrors what the JS
    /// regex construction yields.
    #[test]
    fn matcher_table() {
        let rows = [
            // bare name = thing + subtree
            ("build", "build", true),
            ("build", "build/sub/out.o", true),
            ("build", "src/build", true),
            ("build", "src/build/out.o", true),
            ("build", "builder", false),
            ("build", "src/builder", false),
            ("build", "rebuild", false),
            // leading slash anchors to the root
            ("/build", "build", true),
            ("/build", "build/x", true),
            ("/build", "src/build", false),
            ("/build/out.o", "build/out.o", true),
            ("/build/out.o", "src/build/out.o", false),
            // trailing slash means the same as bare (identical-arm tail)
            ("logs/", "logs", true),
            ("logs/", "logs/x", true),
            ("logs/", "catalogs", false),
            // * within one segment
            ("*.rs", "lib.rs", true),
            ("*.rs", "src/lib.rs", true),
            ("*.rs", "lib.rs.bak", false),
            ("src/*.rs", "src/lib.rs", true),
            ("src/*.rs", "src/a/lib.rs", false),
            // ** across segments. Note "**/temp" does NOT match a root-level
            // "temp": the compiled regex carries a mandatory `/` before the
            // last segment (`files-lane.mjs:116-130`) — parity over
            // gitignore familiarity.
            ("**/temp", "a/temp", true),
            ("**/temp", "a/b/temp", true),
            ("**/temp", "temp", false),
            ("**/temp", "a/b/temp/out.o", true),
            ("a/**/b", "a/x/y/b", true),
            ("a/**", "a", false),
            ("a/**", "a/b", true),
            ("a/**", "a/b/c/d", true),
            // mid-segment ** spans slashes too ('a**b' -> 'a.*b')
            ("a**b", "axb", true),
            ("a**b", "a/x/b", true),
            ("a**b", "abc", false),
            // regex metacharacters are LITERAL
            ("file.txt", "file.txt", true),
            ("file.txt", "filextxt", false),
            ("a+b", "a+b", true),
            ("a+b", "aab", false),
            ("x[1]", "x[1]", true),
            ("x[1]", "x1", false),
            ("c(a)", "c(a)", true),
            // NEGATION ATTEMPTS ARE LITERAL: '!' is an ordinary character,
            // so these can only match paths containing a '!'-prefixed
            // segment — they never re-include anything.
            ("!keep", "!keep", true),
            ("!keep", "keep", false),
            ("!.git/config", ".git/config", false),
            ("!.git/config", "sub/!keep", false),
            ("!keep", "sub/!keep", true),
            // degenerate bodies match nothing
            ("/", "anything", false),
            ("//", "anything", false),
            ("", "anything", false),
            // non-ASCII names match by code point
            ("café", "café", true),
            ("café", "cafe", false),
        ];
        for (pattern, path, expected) in rows {
            assert_eq!(
                ignore_matches(path, pattern),
                expected,
                "pattern {pattern:?} vs path {path:?}"
            );
        }
    }

    #[test]
    fn parse_drops_blanks_comments_and_crlf() {
        assert_eq!(
            parse_ignore("build\r\n\r\n# comment\r\n  *.log  \n\n\n# another\ntarget/"),
            vec!["build", "*.log", "target/"]
        );
        assert_eq!(parse_ignore(""), Vec::<String>::new());
        assert_eq!(parse_ignore("   \n\t\n"), Vec::<String>::new());
    }

    #[test]
    fn is_ignored_any_pattern_wins() {
        let ignore = IgnoreSet::explicit(None, vec!["node_modules".into(), "*.pem".into()]);
        assert!(is_ignored("a/node_modules/x.js", &ignore));
        assert!(is_ignored("secrets.pem", &ignore));
        assert!(!is_ignored("src/main.rs", &ignore));
        assert!(!is_ignored("src/main.rs", &IgnoreSet::none()));
    }

    #[test]
    fn selection_is_exact_or_subtree_never_substring() {
        let selectors = vec!["src".to_string(), "one.txt".to_string()];
        assert!(in_selection(&selectors, "src"));
        assert!(in_selection(&selectors, "src/lib.rs"));
        assert!(in_selection(&selectors, "one.txt"));
        assert!(!in_selection(&selectors, "srcward"));
        assert!(!in_selection(&selectors, "one.txt.bak"));
        assert!(in_selection(&[String::new()], "anything/at/all"));
    }

    #[test]
    fn star_and_globstar_keep_the_frozen_line_terminator_distinction() {
        assert!(ignore_matches("a\nb", "*"));
        assert!(!ignore_matches("a\nb", "**"));
        assert!(!ignore_matches("a\u{2028}b", "**/b"));
        assert!(ignore_matches("a/b", "***"));
    }

    #[test]
    fn implicit_prefix_and_descendant_tail_do_not_cross_line_terminators() {
        for terminator in ['\n', '\r', '\u{2028}', '\u{2029}'] {
            assert!(!ignore_matches(&format!("build/a{terminator}b"), "build"));
            assert!(!ignore_matches(&format!("a{terminator}/b"), "b"));
        }
        assert!(ignore_matches("safe/build/child", "build"));
    }

    #[test]
    fn hostile_star_pattern_cannot_hang_the_matcher() {
        // Former exponential-backtracking bait: many globstars against a
        // long non-match must remain promptly polynomial under the NFA.
        let pattern = "**/**/**/**/**/**/**/**/**/**/zzz";
        let path = "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z".repeat(8);
        let start = std::time::Instant::now();
        assert!(!ignore_matches(&path, pattern));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "polynomial matcher exceeded its wall-clock bound: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn near_limit_wildcard_patterns_have_a_small_reachable_work_bound() {
        let all_stars = "*".repeat(1024 * 1024 - 1);
        let deep_nonmatch = "a/".repeat(2048);
        let too_many_segments = "**/".repeat((1024 * 1024 - 1) / 3);
        let viable_many_starts = "*/".repeat(2048);
        let start = std::time::Instant::now();
        assert!(ignore_matches(&deep_nonmatch, &all_stars));
        assert!(!ignore_matches(&deep_nonmatch, &too_many_segments));
        assert!(ignore_matches(&deep_nonmatch, &viable_many_starts));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "near-limit patterns exceeded their work bound: {:?}",
            start.elapsed()
        );
    }
}
