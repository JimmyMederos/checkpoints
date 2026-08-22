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
//! backtracking matcher over parsed tokens is exact.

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

    let main = compile_body(body);
    // The `(?:/.*)?` tail: any pattern covers the named thing AND everything
    // beneath it, whether or not it was written with a trailing slash.
    let mut with_tail = main.clone();
    with_tail.push(Tok::Slash);
    with_tail.push(Tok::Globstar);

    let subject: Vec<char> = rel_path.chars().collect();
    // Unanchored patterns get the `(?:.*/)?` prefix: they may start after any
    // `/`. Anchored ones must match from the root. ONE shared step budget
    // spans every start offset and both tail variants — a hostile pattern is
    // bounded by total work, not by work-per-attempt.
    let start_offsets: Vec<usize> = if anchored {
        vec![0]
    } else {
        (0..=subject.len())
            .filter(|&j| j == 0 || subject[j - 1] == '/')
            .collect()
    };
    let mut steps = MATCH_STEP_BUDGET;
    for &j in &start_offsets {
        if steps == 0 {
            break;
        }
        if match_tokens(&main, &subject[j..], &mut steps) {
            return true;
        }
        if match_tokens(&with_tail, &subject[j..], &mut steps) {
            return true;
        }
    }
    false
}

/// Is this path covered by the given ignore set? (`isIgnored`,
/// `files-lane.mjs:135-137`.)
pub fn is_ignored(rel_path: &str, ignore: &IgnoreSet) -> bool {
    ignore.patterns.iter().any(|p| ignore_matches(rel_path, p))
}

/// Backtracking step ceiling per attempt. The matcher explores splits
/// exponentially in pathological `**`-heavy patterns against long paths;
/// patterns come from a user-editable file, so a hostile ignore file must
/// not be able to hang a capture. Exhaustion answers NO-match (an ignored
/// path lost to a DoS guard is a far smaller wrong than a hung capture).
const MATCH_STEP_BUDGET: u32 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    /// One literal character (everything non-`*`; JS escapes `[.+^${}()|[\]\\]`
    /// into the regex, which is a no-op for a token matcher).
    Lit(char),
    /// `*` → `[^/]*`
    Star,
    /// `**` (or any run ≥ 2 stars) → `.*`, which crosses `/`.
    Globstar,
    Slash,
}

/// Compile a pattern BODY (anchors already stripped) into tokens. Segment
/// splitting mirrors the JS join-over-`/`: star runs collapse so that ≥2
/// consecutive stars are one cross-segment globstar — which is exactly what
/// the JS alternation `\*\*|\*` produces (`***` → `.*[^/]*` ≡ `.*`).
fn compile_body(body: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    for (index, segment) in body.split('/').enumerate() {
        if index > 0 {
            toks.push(Tok::Slash);
        }
        let mut stars = 0usize;
        for c in segment.chars() {
            if c == '*' {
                stars += 1;
            } else {
                push_star_run(&mut toks, stars);
                stars = 0;
                toks.push(Tok::Lit(c));
            }
        }
        push_star_run(&mut toks, stars);
    }
    toks
}

fn push_star_run(toks: &mut Vec<Tok>, stars: usize) {
    if stars >= 2 {
        toks.push(Tok::Globstar);
    } else if stars == 1 {
        toks.push(Tok::Star);
    }
}

fn match_tokens(toks: &[Tok], s: &[char], steps: &mut u32) -> bool {
    if *steps == 0 {
        return false;
    }
    *steps -= 1;
    match toks.split_first() {
        None => s.is_empty(),
        Some((Tok::Lit(c), rest)) => s.first() == Some(c) && match_tokens(rest, &s[1..], steps),
        Some((Tok::Slash, rest)) => s.first() == Some(&'/') && match_tokens(rest, &s[1..], steps),
        Some((Tok::Star, rest)) => {
            // Consume a run of NON-slash characters, shortest first.
            let mut consumed = 0usize;
            loop {
                if match_tokens(rest, &s[consumed..], steps) {
                    return true;
                }
                if consumed >= s.len() || s[consumed] == '/' {
                    return false;
                }
                consumed += 1;
            }
        }
        Some((Tok::Globstar, rest)) => {
            // Consume anything, including `/`.
            for split in 0..=s.len() {
                if match_tokens(rest, &s[split..], steps) {
                    return true;
                }
            }
            false
        }
    }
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
    fn hostile_star_pattern_cannot_hang_the_matcher() {
        // Exponential backtracking bait: many globstars against a long
        // non-matching path. Must answer false promptly via the step budget.
        let pattern = "**/**/**/**/**/**/**/**/**/**/zzz";
        let path = "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z".repeat(8);
        let start = std::time::Instant::now();
        assert!(!ignore_matches(&path, pattern));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "matcher exceeded its step budget wall clock: {:?}",
            start.elapsed()
        );
    }
}
