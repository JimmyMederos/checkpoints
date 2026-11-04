//! The pre-compilation Rust matcher, retained as an independent test oracle.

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
            || (subject[end] == '/' && subject[end + 1..].iter().all(|&c| !is_line_terminator(c)))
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
