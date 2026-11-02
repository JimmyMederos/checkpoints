//! `.ckptignore` — parse + match semantics. This is NOT
//! gitignore and deliberately smaller:
//!
//! - a leading `/` anchors the pattern to the capture root;
//! - a trailing `/` means the thing AND everything beneath it — and because
//!   this is folded into an `(?:/.*)?` tail, `build` and `build/` are the
//!   SAME pattern here;
//! - `*` matches within one segment, `**` matches across segments
//!   (including mid-segment: `a**b` → `a.*b`, which can span `/`);
//! - there is NO negation: a leading `!` is an ordinary literal character.
//!   A pattern like `!.git/config` can therefore only ever match paths that
//!   literally contain a `!…` segment — it cannot pull an ignored path back
//!   into a capture. (Boundary protection does not rely on this; see
//!   [`crate::walk`] for the boundary-before-ignore precedence.)
//!
//! The matcher below implements the equivalent regex construction
//! without pulling in a regex engine: the
//! generated grammar is only literals, `[^/]*`, `.*` and `/`, so a small
//! NFA over parsed tokens is exact and polynomially bounded.

use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, RootedDir};

use checkpoint_format::CheckpointError;

/// The one ignore file this lane reads. Never gitignore, never a global config.
pub const IGNORE_FILE: &str = ".ckptignore";

/// An ignore set: where it came from and its patterns. `source` is
/// `Some(IGNORE_FILE)` when read from the root and whatever the caller
/// supplied otherwise; `None` + empty patterns is "no ignore file", which is
/// a real absence, never a silent empty set.
///
/// The patterns are compiled once, when the set is built, so the per-entry
/// walk never re-parses them. The fields are private so the compiled form
/// can never drift from the text it was compiled from.
#[derive(Debug, Clone)]
pub struct IgnoreSet {
    source: Option<String>,
    patterns: Vec<String>,
    compiled: Vec<Compiled>,
}

impl PartialEq for IgnoreSet {
    fn eq(&self, other: &Self) -> bool {
        // `compiled` is a pure function of `patterns`.
        self.source == other.source && self.patterns == other.patterns
    }
}

impl Eq for IgnoreSet {}

impl IgnoreSet {
    /// The `{source: null, patterns: []}` shape used when the root has
    /// no `.ckptignore`.
    pub fn none() -> Self {
        Self::explicit(None, Vec::new())
    }

    /// A set parsed from a `.ckptignore` body.
    pub fn from_text(text: &str) -> Self {
        Self::explicit(Some(IGNORE_FILE.to_string()), parse_ignore(text))
    }

    /// A caller-supplied set.
    pub fn explicit(source: Option<String>, patterns: Vec<String>) -> Self {
        let compiled = patterns.iter().map(|p| Compiled::new(p)).collect();
        IgnoreSet {
            source,
            patterns,
            compiled,
        }
    }

    /// Where the set came from (`None` when there was no ignore file).
    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }

    /// The patterns, in file order.
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }
}

/// Parse an ignore-file body into patterns: lines split on `\r?\n`, each trimmed; blank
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
/// ENOENT is a real absence
/// ([`IgnoreSet::none`]); every OTHER error propagates typed rather than
/// silently restoring an empty ignore set. The read runs under an explicit
/// 1 MiB budget (`fs/budget-exceeded` on breach); a megabyte of ignore
/// file is pathological. Invalid UTF-8 decodes lossily, with replacement
/// characters.
pub fn read_ignore<D: DirHandle>(root: &RootedDir<D>) -> Result<IgnoreSet, CheckpointError> {
    match read_ignore_bytes(root)? {
        None => Ok(IgnoreSet::none()),
        Some(bytes) => Ok(IgnoreSet::from_text(&String::from_utf8_lossy(&bytes))),
    }
}

/// The raw bytes of the ignore file at a rooted authority (`None` when
/// absent), under the same 1 MiB budget as [`read_ignore`]. For a caller that
/// also needs the file's hash and so must not read it twice.
pub fn read_ignore_bytes<D: DirHandle>(
    root: &RootedDir<D>,
) -> Result<Option<Vec<u8>>, CheckpointError> {
    const IGNORE_BUDGET: ByteBudget = ByteBudget::custom("files-ignore", 1024 * 1024);
    root.read_file_bounded(IGNORE_FILE, IGNORE_BUDGET)
}

/// Does a repo-relative POSIX path match one ignore pattern? See the module docs for
/// the semantics. This compiles the pattern on every call; anything that
/// tests many paths should build an [`IgnoreSet`] and use [`is_ignored`].
pub fn ignore_matches(rel_path: &str, pattern: &str) -> bool {
    Compiled::new(pattern).matches(rel_path)
}

/// A `.ckptignore` line that excludes `rel_path`: the path anchored to the
/// root, for a refusal to quote. Only `*` is special in a pattern, so the
/// line is the path itself, except where a line cannot spell it: a line
/// break inside a name becomes `*`, and a `*` is appended after trailing
/// whitespace that reading the file would trim. Those, and a `*` in the
/// name, can make the line cover a few neighbors too; it always covers
/// `rel_path`.
pub fn exact_ignore_line(rel_path: &str) -> String {
    let mut line = String::with_capacity(rel_path.len() + 2);
    line.push('/');
    line.extend(
        rel_path
            .chars()
            .map(|c| if matches!(c, '\n' | '\r') { '*' } else { c }),
    );
    if line.ends_with(char::is_whitespace) {
        line.push('*');
    }
    line
}

/// Is this path covered by the given ignore set?
pub fn is_ignored(rel_path: &str, ignore: &IgnoreSet) -> bool {
    ignore
        .compiled
        .iter()
        .any(|pattern| pattern.matches(rel_path))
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

/// One pattern, compiled. The leading/trailing `/` strip happens here, once.
#[derive(Debug, Clone)]
struct Compiled {
    anchored: bool,
    kind: Kind,
}

#[derive(Debug, Clone)]
enum Kind {
    /// A degenerate body (`""`, `/`, `//`): matches nothing.
    Never,
    /// No `*` at all: matched by name/segment on the raw bytes, with no
    /// allocation and no automaton.
    Literal(String),
    /// Contains `*`: the canonical token stream. `needle` is its longest run
    /// of adjacent literals (empty if none); every match must contain it as a
    /// substring, so a path without it is rejected before any automaton runs.
    Wild {
        toks: Vec<Tok>,
        lit_count: usize,
        needle: String,
    },
}

impl Compiled {
    fn new(pattern: &str) -> Self {
        let anchored = pattern.starts_with('/');
        // One leading `/` and one trailing `/` stripped, each AT MOST once —
        // `replace(/^\//u)` / `replace(/\/$/u)` semantics, not `trim_matches`.
        let body = pattern.strip_prefix('/').unwrap_or(pattern);
        let body = body.strip_suffix('/').unwrap_or(body);
        let kind = if body.is_empty() {
            Kind::Never
        } else if !body.contains('*') {
            Kind::Literal(body.to_string())
        } else {
            let toks = compile_body(body);
            let lit_count = toks.iter().filter(|t| matches!(t, Tok::Lit(_))).count();
            let (mut best, mut run) = (String::new(), String::new());
            for tok in &toks {
                match tok {
                    Tok::Lit(c) => run.push(*c),
                    _ => {
                        if run.len() > best.len() {
                            best = std::mem::take(&mut run);
                        }
                        run.clear();
                    }
                }
            }
            if run.len() > best.len() {
                best = run;
            }
            Kind::Wild {
                toks,
                lit_count,
                needle: best,
            }
        };
        Compiled { anchored, kind }
    }

    fn matches(&self, rel_path: &str) -> bool {
        match &self.kind {
            Kind::Never => false,
            Kind::Literal(lit) => literal_matches(rel_path, lit, self.anchored),
            Kind::Wild {
                toks,
                lit_count,
                needle,
            } => {
                if !needle.is_empty() && !rel_path.contains(needle.as_str()) {
                    return false;
                }
                WILD_SCRATCH.with(|cell| {
                    let mut guard = cell.borrow_mut();
                    let Scratch { chars, cur, next } = &mut *guard;
                    if rel_path.is_ascii() {
                        wild_matches(
                            toks,
                            *lit_count,
                            rel_path.as_bytes(),
                            self.anchored,
                            cur,
                            next,
                        )
                    } else {
                        chars.clear();
                        chars.extend(rel_path.chars());
                        wild_matches(toks, *lit_count, chars, self.anchored, cur, next)
                    }
                })
            }
        }
    }
}

/// Reusable buffers for the wildcard automaton, so the hot loop allocates
/// only while a thread's buffers are still growing to the longest path.
#[derive(Default)]
struct Scratch {
    chars: Vec<char>,
    cur: Vec<bool>,
    next: Vec<bool>,
}

thread_local! {
    static WILD_SCRATCH: std::cell::RefCell<Scratch> = std::cell::RefCell::new(Scratch::default());
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Does a line terminator START at byte `i`? `bytes` begins on a char
/// boundary, so an `0xE2` is always a lead byte: U+2028/U+2029 are exactly
/// `E2 80 A8` / `E2 80 A9`.
fn line_terminator_at(bytes: &[u8], i: usize) -> bool {
    match bytes[i] {
        b'\n' | b'\r' => true,
        0xE2 => bytes.get(i + 1) == Some(&0x80) && matches!(bytes.get(i + 2), Some(0xA8 | 0xA9)),
        _ => false,
    }
}

fn has_line_terminator(bytes: &[u8]) -> bool {
    (0..bytes.len()).any(|i| line_terminator_at(bytes, i))
}

/// A pattern with no `*`: the thing named by `lit` (plus everything below
/// it). Unanchored, it may begin at the start of the path or after any `/`
/// that is not preceded by a line terminator (the `(?:.*/)?` prefix
/// cannot cross one), and it must end at the end of the path or at a `/`
/// with no line terminator after it (the `(?:/.*)?` tail). Matching bytes is
/// matching code points: UTF-8 is self-synchronizing and every start tried is
/// a char boundary.
fn literal_matches(path: &str, lit: &str, anchored: bool) -> bool {
    let (p, l) = (path.as_bytes(), lit.as_bytes());
    if l.len() > p.len() {
        return false;
    }
    let mut start = 0;
    loop {
        if p[start..].starts_with(l) {
            let end = start + l.len();
            if end == p.len() || (p[end] == b'/' && !has_line_terminator(&p[end + 1..])) {
                return true;
            }
        }
        if anchored {
            return false;
        }
        // Next legal start: just after the next `/`, unless a line
        // terminator comes first (then no later start is legal).
        let mut i = start;
        start = loop {
            if i >= p.len() {
                return false;
            }
            if p[i] == b'/' {
                break i + 1;
            }
            if line_terminator_at(p, i) {
                return false;
            }
            i += 1;
        };
        if l.len() > p.len() - start {
            return false;
        }
    }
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
                // Pairs tokenize as `.*`; adjacent `.*` pieces are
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

/// One subject unit: a byte (ASCII path) or a char (anything else).
trait Unit: Copy {
    fn is_slash(self) -> bool;
    fn is_terminator(self) -> bool;
    fn is_char(self, c: char) -> bool;
}

impl Unit for u8 {
    fn is_slash(self) -> bool {
        self == b'/'
    }
    fn is_terminator(self) -> bool {
        matches!(self, b'\n' | b'\r')
    }
    fn is_char(self, c: char) -> bool {
        u32::from(self) == u32::from(c)
    }
}

impl Unit for char {
    fn is_slash(self) -> bool {
        self == '/'
    }
    fn is_terminator(self) -> bool {
        is_line_terminator(self)
    }
    fn is_char(self, c: char) -> bool {
        self == c
    }
}

/// The NFA over the canonical tokens, exactly as before but over reusable
/// buffers. Every literal consumes one unit, so a path shorter than the
/// literal count cannot match; after star-run canonicalization the work is
/// `tokens * len`, independent of the accepted ignore-file byte ceiling.
fn wild_matches<U: Unit>(
    toks: &[Tok],
    lit_count: usize,
    text: &[U],
    anchored: bool,
    cur: &mut Vec<bool>,
    next: &mut Vec<bool>,
) -> bool {
    let len = text.len();
    if lit_count > len {
        return false;
    }
    // Unanchored patterns get the `(?:.*/)?` prefix: they may start after any
    // `/` that no line terminator precedes. Anchored ones start at the root.
    // The union of all legal starts is one NFA initial state.
    cur.clear();
    cur.resize(len + 1, false);
    cur[0] = true;
    if !anchored {
        for j in 1..=len {
            let prev = text[j - 1];
            if prev.is_terminator() {
                break;
            }
            if prev.is_slash() {
                cur[j] = true;
            }
        }
    }
    for token in toks {
        next.clear();
        next.resize(len + 1, false);
        match token {
            Tok::Lit(want) => {
                for index in 0..len {
                    if cur[index] && text[index].is_char(*want) {
                        next[index + 1] = true;
                    }
                }
            }
            Tok::Star | Tok::Globstar => {
                let star = matches!(token, Tok::Star);
                let mut open = false;
                for index in 0..=len {
                    if cur[index] {
                        open = true;
                    }
                    if open {
                        next[index] = true;
                    }
                    if index < len {
                        let c = text[index];
                        if (star && c.is_slash()) || (!star && c.is_terminator()) {
                            open = false;
                        }
                    }
                }
            }
        }
        std::mem::swap(cur, next);
        if !cur.iter().any(|&reachable| reachable) {
            return false;
        }
    }
    // `(?:/.*)?`: every match covers the named thing and everything below
    // it, so it may stop only at the end or at a `/` with no line
    // terminator after it.
    let last_terminator = text.iter().rposition(|c| c.is_terminator());
    (0..=len).any(|end| {
        cur[end]
            && (end == len
                || (text[end].is_slash() && last_terminator.is_none_or(|last| last <= end)))
    })
}

#[cfg(test)]
/// The pre-compilation matcher, kept verbatim as the differential oracle.
mod oracle {
    /// Does a repo-relative POSIX path match one ignore pattern? See the module docs for
    /// the semantics.
    pub fn oracle_matches(rel_path: &str, pattern: &str) -> bool {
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
            // The prefix is `(?:.*/)?`, and a regex `.` without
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
                || (subject[end] == '/'
                    && subject[end + 1..].iter().all(|&c| !is_line_terminator(c)))
            {
                return true;
            }
        }
        false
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
                    // Pairs tokenize as `.*`; adjacent `.*` pieces are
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Table test: (pattern, path, expected). Every row is what the regex
    /// construction yields.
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
            // last segment — parity over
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
            // so are the glob characters gitignore knows, and `\`
            ("a?c", "a?c", true),
            ("a?c", "abc", false),
            ("x[12]", "x1", false),
            (r"a\*", r"a\b", true),
            (r"a\*", "a*", false),
            // an unanchored pattern with a slash still floats to any depth
            ("docs/api", "site/docs/api", true),
            ("docs/api", "site/docs/api/x", true),
            // case-sensitive
            ("build", "Build", false),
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

    /// Deterministic xorshift64*: no dependency, same sequence everywhere.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() >> 11) as usize % n
        }
        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.below(items.len())]
        }
    }

    /// Characters the generators draw from. The syntax has no negation,
    /// classes or escapes, so `! [ ] \ ?` must behave as the plain literals
    /// they are; line terminators, multi-byte and 4-byte characters probe the
    /// byte-wise paths.
    const ALPHABET: [char; 17] = [
        'a', 'b', 'a', 'b', '.', '-', '!', '[', ']', '\\', '?', 'é', '\n', '\u{2028}', 'x', '\r',
        '😀',
    ];

    fn random_pattern(rng: &mut Rng) -> String {
        let mut out = String::new();
        if rng.below(4) == 0 {
            out.push('/');
        }
        if rng.below(10) == 0 {
            out.push('/');
        }
        for _ in 0..rng.below(8) {
            match rng.below(10) {
                0 | 1 => out.push('*'),
                2 => out.push_str("**"),
                3 => out.push('/'),
                4 => out.push_str("***"),
                _ => out.push(rng.pick(&ALPHABET)),
            }
        }
        if rng.below(4) == 0 {
            out.push('/');
        }
        if rng.below(30) == 0 {
            out.push_str("//");
        }
        out
    }

    fn random_path(rng: &mut Rng) -> String {
        let mut out = String::new();
        for i in 0..rng.below(5) {
            if i > 0 || rng.below(20) == 0 {
                out.push('/');
            }
            for _ in 0..rng.below(5) {
                out.push(rng.pick(&ALPHABET));
            }
        }
        out
    }

    /// A path built FROM the pattern (each `*` replaced by a few random
    /// characters), optionally wrapped in extra leading/trailing segments, so
    /// a healthy share of the comparisons are true matches.
    fn path_from_pattern(rng: &mut Rng, pattern: &str) -> String {
        let mut out = String::new();
        if rng.below(2) == 0 {
            out.push_str(rng.pick(&["x/", "a/b/", "é/", "a\n/", "\u{2028}/"]));
        }
        for c in pattern.trim_start_matches('/').chars() {
            if c == '*' {
                for _ in 0..rng.below(4) {
                    out.push(rng.pick(&ALPHABET));
                }
            } else {
                out.push(c);
            }
        }
        if rng.below(2) == 0 {
            out.push_str(rng.pick(&["/y", "/a/b", "/é", "/a\nb", "/\r"]));
        }
        out
    }

    /// The compiled matcher agrees with the original, uncompiled one on a
    /// large seeded sample: every comparison is a (pattern, path) pair, and
    /// the whole-set `is_ignored` answer must equal the oracle's `any`.
    #[test]
    fn compiled_matcher_agrees_with_the_original_on_a_seeded_sample() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut compared, mut matched) = (0u64, 0u64);
        for _ in 0..6_000 {
            let pattern = random_pattern(&mut rng);
            let set = IgnoreSet::explicit(None, vec![pattern.clone()]);
            let mut paths: Vec<String> = (0..24).map(|_| random_path(&mut rng)).collect();
            paths.extend((0..24).map(|_| path_from_pattern(&mut rng, &pattern)));
            for path in &paths {
                let want = oracle::oracle_matches(path, &pattern);
                assert_eq!(
                    ignore_matches(path, &pattern),
                    want,
                    "ignore_matches: pattern {pattern:?} vs path {path:?}"
                );
                assert_eq!(
                    is_ignored(path, &set),
                    want,
                    "is_ignored: pattern {pattern:?} vs path {path:?}"
                );
                compared += 1;
                matched += u64::from(want);
            }
        }
        // A vacuous sample (all false, or all true) would prove nothing.
        assert!(compared >= 280_000, "sample too small: {compared}");
        assert!(
            matched * 10 >= compared && matched * 10 <= compared * 9,
            "matches must be a real share of the sample, got {matched}/{compared}"
        );
    }

    /// Multi-pattern sets, as `.ckptignore` files are used.
    #[test]
    fn compiled_set_agrees_with_the_original_any_semantics() {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        for _ in 0..2_000 {
            let patterns: Vec<String> = (0..1 + rng.below(20))
                .map(|_| random_pattern(&mut rng))
                .collect();
            let set = IgnoreSet::explicit(None, patterns.clone());
            for _ in 0..30 {
                let path = if rng.below(2) == 0 {
                    random_path(&mut rng)
                } else {
                    let p = patterns[rng.below(patterns.len())].clone();
                    path_from_pattern(&mut rng, &p)
                };
                let want = patterns
                    .iter()
                    .any(|pattern| oracle::oracle_matches(&path, pattern));
                assert_eq!(
                    is_ignored(&path, &set),
                    want,
                    "patterns {patterns:?} vs path {path:?}"
                );
            }
        }
    }

    /// Exhaustive over a tiny alphabet: every pattern and path up to a short
    /// length, so no small corner depends on the random sample.
    #[test]
    fn compiled_matcher_agrees_with_the_original_exhaustively_on_small_inputs() {
        fn all_strings(alphabet: &[char], max_len: usize) -> Vec<String> {
            let mut all = vec![String::new()];
            let mut frontier = vec![String::new()];
            for _ in 0..max_len {
                let mut next = Vec::new();
                for base in &frontier {
                    for &c in alphabet {
                        let mut s = base.clone();
                        s.push(c);
                        next.push(s);
                    }
                }
                all.extend(next.iter().cloned());
                frontier = next;
            }
            all
        }
        let patterns = all_strings(&['a', '*', '/', '\n'], 5);
        let paths = all_strings(&['a', '/', '\n', 'é'], 5);
        for pattern in &patterns {
            for path in &paths {
                assert_eq!(
                    ignore_matches(path, pattern),
                    oracle::oracle_matches(path, pattern),
                    "pattern {pattern:?} vs path {path:?}"
                );
            }
        }
    }

    /// The line a refusal quotes, written into `.ckptignore` and read back,
    /// excludes the very path it was made for.
    #[test]
    fn the_exact_line_survives_the_file_and_excludes_its_path() {
        for rel in [
            "run-2026-11-02T10:00.log",
            "logs/notes.",
            "logs/draft ",
            "logs/draft\u{a0}",
            "a\\b",
            "logs/caf\\xe9.log",
            "#hash",
            "!bang",
            " lead",
            "line\nbreak",
            "cr\r",
            "x*y",
            "dir:/deep/file",
        ] {
            let line = exact_ignore_line(rel);
            let set = IgnoreSet::from_text(&format!("# header\n{line}\n"));
            assert_eq!(set.patterns(), [line.as_str()], "{rel:?}");
            assert!(is_ignored(rel, &set), "{line:?} must exclude {rel:?}");
        }
        assert_eq!(exact_ignore_line("a:b"), "/a:b");
        assert_eq!(exact_ignore_line("logs/draft "), "/logs/draft *");
        // Anchored: the same name elsewhere is not swept along.
        let set = IgnoreSet::from_text(&exact_ignore_line("a:b"));
        assert!(!is_ignored("sub/a:b", &set));
    }
}
