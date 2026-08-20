//! The ignore-pattern matcher — a token-level port of `ignoreMatches` and
//! `inSelection` from the frozen JS (`src/files-lane.mjs:104-137,1000-1007`).
//!
//! The JS builds a regular expression; this port matches the SAME language
//! directly, token by token, so no regex dependency enters the workspace:
//!
//! - a leading `/` anchors the pattern to the root (`src/files-lane.mjs:112`);
//! - one trailing `/` is stripped — `build` and `build/` mean the same thing
//!   (`:113`, and the comment at `:125-128`);
//! - an empty pattern body never matches (`:114`);
//! - `**` compiles to `.*` and `*` to `[^/]*` (`:116-123`). With the regex
//!   `u` flag these are CODE POINT classes: `*` therefore also matches line
//!   terminators, while `.` in `.*` does NOT (`\n`, `\r`, U+2028, U+2029).
//!   Both facts are reproduced below — a filename containing a newline
//!   matches `*` but not `**`, exactly as the JS regex answers;
//! - every other character is literal (the JS escapes regex metacharacters
//!   before substituting the wildcards, `:120-121`);
//! - unanchored patterns may start at any segment boundary
//!   (`^(?:.*/)?…`, `:130`) and every match may end early at a segment
//!   boundary — "any pattern covers the named thing AND everything beneath
//!   it" (`(?:/.*)?`, `:129`).
//!
//! Matching runs as a small NFA over character positions, so a hostile
//! pattern (`*a*a*a*…` from a hostile manifest's recorded ignore set) costs
//! O(tokens × path length) rather than exponential backtracking.

/// One glob token: the JS regex pieces after escaping and substitution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    /// A literal character (everything the JS escapes).
    Lit(char),
    /// `[^/]*` — any run within one segment, line terminators included.
    Star,
    /// `.*` — any run across segments, line terminators EXCLUDED (JS `.`).
    StarStar,
}

/// The JS regex `.` (with the `u` flag): every code point except the four
/// line terminators.
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Tokenize the pattern body exactly as the JS substitution does:
/// `/\*\*|\*/g` reads left to right and takes `**` before `*`, so `***`
/// becomes `.*` + `[^/]*` — reproduced here as StarStar then Star.
fn tokenize(body: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '*' {
            if chars.peek() == Some(&'*') {
                chars.next();
                tokens.push(Token::StarStar);
            } else {
                tokens.push(Token::Star);
            }
        } else {
            tokens.push(Token::Lit(c));
        }
    }
    tokens
}

/// Every end position reachable by matching `tokens` against
/// `text[start..]`, starting exactly at `start`. NFA simulation over a
/// position bitset; each wildcard extends reachability in one linear scan.
fn match_ends(tokens: &[Token], text: &[char], start: usize) -> Vec<usize> {
    let len = text.len();
    let mut current = vec![false; len + 1];
    current[start] = true;
    for token in tokens {
        let mut next = vec![false; len + 1];
        match token {
            Token::Lit(want) => {
                for (i, &reachable) in current.iter().enumerate().take(len) {
                    if reachable && text[i] == *want {
                        next[i + 1] = true;
                    }
                }
            }
            Token::Star | Token::StarStar => {
                // `skip` is the character this wildcard may NOT consume.
                let skip = |c: char| {
                    if matches!(token, Token::Star) {
                        c == '/'
                    } else {
                        is_line_terminator(c)
                    }
                };
                let mut open = false;
                for j in 0..=len {
                    if current[j] {
                        open = true;
                    }
                    if open {
                        next[j] = true;
                    }
                    // Consuming text[j] reaches j+1; a skipped character
                    // closes the run before that.
                    if j < len && skip(text[j]) {
                        open = false;
                    }
                }
            }
        }
        current = next;
    }
    current
        .iter()
        .enumerate()
        .filter_map(|(j, &reachable)| reachable.then_some(j))
        .collect()
}

/// Does `rel_path` match `pattern`? Port of `ignoreMatches`
/// (`src/files-lane.mjs:104-132`). `rel_path` is a repo-relative POSIX
/// path, as the walk produces it.
pub fn ignore_matches(rel_path: &str, pattern: &str) -> bool {
    let anchored = pattern.starts_with('/');
    let body = pattern.strip_prefix('/').unwrap_or(pattern);
    let body = body.strip_suffix('/').unwrap_or(body);
    if body.is_empty() {
        return false;
    }
    let tokens = tokenize(body);
    let text: Vec<char> = rel_path.chars().collect();
    // Unanchored: the body may start at position 0 or right after any '/'
    // (`^(?:.*/)?`). Anchored: position 0 only.
    let mut starts = vec![0];
    if !anchored {
        starts.extend(text.iter().enumerate().filter_map(|(i, &c)| {
            if c == '/' {
                Some(i + 1)
            } else {
                None
            }
        }));
    }
    for start in starts {
        for end in match_ends(&tokens, &text, start) {
            // `(?:/.*)?`: the match may consume the whole path or stop at a
            // segment boundary, covering everything beneath.
            if end == text.len() || text[end] == '/' {
                return true;
            }
        }
    }
    false
}

/// Is `rel_path` covered by any of `patterns`? (`isIgnored`,
/// `src/files-lane.mjs:135-137`.)
pub fn is_ignored(rel_path: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| ignore_matches(rel_path, pattern))
}

/// Does a selector name this manifest path? Port of `inSelection`
/// (`src/files-lane.mjs:1000-1007`): `""` is the whole root; a selector is
/// the path itself or a directory prefix carrying its own separator —
/// NEVER a substring test (`MUTANT:selector-matches-by-substring`).
pub fn in_selection(selectors: &[String], rel_path: &str) -> bool {
    selectors.iter().any(|selector| {
        selector.is_empty() || rel_path == selector || rel_path.starts_with(&format!("{selector}/"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_cover_themselves_and_everything_beneath() {
        assert!(ignore_matches("build", "build"));
        assert!(ignore_matches("build/out.o", "build"));
        assert!(ignore_matches("src/build/out.o", "build")); // unanchored
        assert!(ignore_matches("build", "build/")); // trailing slash collapses
        assert!(!ignore_matches("buildx", "build")); // no substring match
        assert!(!ignore_matches("mybuild/x", "build")); // segment boundary required
    }

    #[test]
    fn anchored_patterns_only_match_from_the_root() {
        assert!(ignore_matches("exact.txt", "/exact.txt"));
        assert!(ignore_matches("exact.txt/nested", "/exact.txt"));
        assert!(!ignore_matches("sub/exact.txt", "/exact.txt"));
    }

    #[test]
    fn star_stays_within_one_segment() {
        assert!(ignore_matches("a.log", "*.log"));
        assert!(ignore_matches("x/a.log", "*.log"));
        // `*` cannot cross `/` — but a match ending at a segment boundary
        // covers everything beneath (`(?:/.*)?`), so `a.log` AS A DIRECTORY
        // covers `a.log/b` either way.
        assert!(ignore_matches("a.log/b", "*.log"));
        assert!(ignore_matches("xa.log", "*.log")); // `[^/]*` covers the stem
        assert!(!ignore_matches("xa.logx", "*.log")); // the literal must close the segment
        assert!(ignore_matches("a.log/b", "*.log/"));
    }

    #[test]
    fn starstar_crosses_segments_but_not_line_terminators() {
        assert!(ignore_matches("docs/a/b/c", "docs/**"));
        assert!(ignore_matches("a/x/y/b", "a/**/b"));
        assert!(!ignore_matches("a/b", "a/**/b")); // the slashes are literal
                                                   // JS `.` excludes line terminators; `[^/]` does not.
        assert!(!ignore_matches("a\nb", "**"));
        assert!(ignore_matches("a\nb", "*"));
        assert!(!ignore_matches("a\u{2028}b", "**/b"));
    }

    #[test]
    fn metacharacters_are_literal() {
        assert!(ignore_matches("a.b", "a.b"));
        assert!(!ignore_matches("axb", "a.b")); // `.` is not a wildcard here
        assert!(ignore_matches("x[+1]", "x[+1]"));
        assert!(ignore_matches("(group)", "(group)"));
    }

    #[test]
    fn empty_bodies_never_match() {
        assert!(!ignore_matches("anything", ""));
        assert!(!ignore_matches("anything", "/"));
    }

    #[test]
    fn triple_star_is_starstar_then_star() {
        // `***` → `.*` + `[^/]*`: crosses segments like `**`. The Star half
        // consumes line terminators even though the StarStar half does not,
        // so the combination from any start position reaches the next `/`
        // regardless — `***` matches everything the tail rule covers.
        assert!(ignore_matches("a/b/c", "***"));
        assert!(ignore_matches("a\nb", "***"));
        // The terminator asymmetry still bites when StarStar stands alone.
        assert!(!ignore_matches("a\nb", "**"));
    }

    #[test]
    fn selection_is_exact_or_prefix_with_separator() {
        let selectors = vec!["src".to_string(), "one.txt".to_string()];
        assert!(in_selection(&selectors, "src"));
        assert!(in_selection(&selectors, "src/lib/a.rs"));
        assert!(in_selection(&selectors, "one.txt"));
        assert!(!in_selection(&selectors, "srcx"));
        assert!(!in_selection(&selectors, "one.txt.bak"));
        // "" is the whole root.
        assert!(in_selection(&[String::new()], "anything/at/all"));
    }
}
