use super::{
    exact_ignore_line, ignore_matches, in_selection, is_ignored, legacy_matcher, oracle,
    parse_ignore, IgnoreSet,
};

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

const LINE_TERMINATORS: [char; 4] = ['\n', '\r', '\u{2028}', '\u{2029}'];

#[test]
fn line_terminators_match_across_unanchored_anchored_globstar_and_descendants() {
    for t in LINE_TERMINATORS {
        // Unanchored literal: prefix and descendant tail cross line terminators.
        assert!(ignore_matches(&format!("secret/a{t}b"), "secret"));
        assert!(ignore_matches(&format!("secret/sub{t}dir/leaf"), "secret"));
        assert!(ignore_matches(&format!("d{t}x/secret"), "secret"));
        assert!(ignore_matches(&format!("d{t}x/secret/a{t}b"), "secret"));
        assert!(ignore_matches(&format!("d{t}x/.env"), ".env"));
        assert!(ignore_matches(&format!("d{t}x/secretname"), "secretname"));
        assert!(ignore_matches(&format!("d{t}x/docs/api/y{t}z"), "docs/api"));
        assert!(!ignore_matches(&format!("secretive/a{t}b"), "secret"));
        assert!(!ignore_matches(&format!("d{t}x/other"), "secret"));

        // Anchored literal and trailing slash: descendant tail crosses line
        // terminators, while root anchoring stays strict.
        assert!(ignore_matches(&format!("secret/a{t}b"), "/secret"));
        assert!(ignore_matches(&format!("secret/a{t}b"), "/secret/"));
        assert!(ignore_matches(&format!("secret/a{t}b"), "secret/"));
        assert!(ignore_matches(&format!("secret/sub{t}dir/leaf"), "/secret"));
        assert!(!ignore_matches(&format!("d{t}x/secret"), "/secret"));
        assert!(!ignore_matches(&format!("d{t}x/secret/a{t}b"), "/secret"));
        assert!(ignore_matches(&format!("a/b/c{t}d"), "/a/b"));
        assert!(!ignore_matches(&format!("x{t}/a/b"), "/a/b"));

        // Single-segment `*` crosses line terminators within a name and
        // unanchored `*.key` matches inside directories containing line
        // terminators, but `*` still never crosses `/`.
        assert!(ignore_matches(&format!("a{t}b"), "*"));
        assert!(ignore_matches(&format!("a{t}b.key"), "*.key"));
        assert!(ignore_matches(&format!("d{t}x/app.key"), "*.key"));
        assert!(ignore_matches(&format!("d{t}x/a{t}b.key"), "*.key"));
        assert!(ignore_matches(&format!("d{t}x/dir.key/leaf{t}z"), "*.key"));
        assert!(ignore_matches(&format!("src/a{t}b.key"), "src/*.key"));
        assert!(ignore_matches(&format!("d{t}x/src/a{t}b.key"), "src/*.key"));
        assert!(!ignore_matches(
            &format!("src/sub{t}dir/a.key"),
            "src/*.key"
        ));
        assert!(!ignore_matches("a/b", "a*b"));
        assert!(!ignore_matches(&format!("a{t}/b"), "a*b"));
        assert!(!ignore_matches(&format!("a/b{t}"), "a*b"));

        // `?` stays a literal character (never matches `/` or line terminators).
        assert!(!ignore_matches("a/c", "a?c"));
        assert!(!ignore_matches(&format!("a{t}c"), "a?c"));
        assert!(ignore_matches(&format!("d{t}x/a?c/z{t}w"), "a?c"));

        // `**` (and `***`) crosses both `/` and line terminators, while
        // `**/temp` still requires a leading `/`.
        assert!(ignore_matches(&format!("a{t}b"), "**"));
        assert!(ignore_matches(&format!("a{t}b/c{t}d"), "**"));
        assert!(ignore_matches(&format!("a{t}b"), "***"));
        assert!(ignore_matches(&format!("a{t}b/temp"), "**/temp"));
        assert!(ignore_matches(&format!("a{t}b/temp/c{t}d"), "**/temp"));
        assert!(!ignore_matches("temp", "**/temp"));
        assert!(!ignore_matches(&format!("a{t}temp"), "**/temp"));
        assert!(ignore_matches(&format!("a/x{t}y/b"), "a/**/b"));
        assert!(ignore_matches(&format!("a/x{t}y/b/c{t}d"), "/a/**/b"));
        assert!(ignore_matches(&format!("d{t}x/a/y{t}z/b"), "a/**/b"));
        assert!(!ignore_matches(&format!("d{t}x/a/y{t}z/b"), "/a/**/b"));
        assert!(ignore_matches(&format!("a/x{t}y"), "a/**"));
        assert!(!ignore_matches("a", "a/**"));
        assert!(ignore_matches(&format!("a{t}/x{t}b"), "a**b"));
        assert!(ignore_matches(&format!("a/b{t}c/d"), "a**d"));
    }
    assert!(ignore_matches("safe/build/child", "build"));
}

#[test]
fn apfs_and_exact_ignores_agree_across_line_separators() {
    for pattern in ["/private", "/privat*", "private", "*.key", "a/**/private"] {
        let exact = IgnoreSet::from_text(pattern);
        let apfs = exact
            .clone()
            .for_apfs(checkpoint_fs::apfs::ApfsNamePolicy::CONSERVATIVE);
        for separator in ['\u{2028}', '\u{2029}', '\u{0085}', '\n', '\r'] {
            let suffix = format!("notes{separator}old");
            if pattern.starts_with('/') {
                assert!(is_ignored(&format!("PRIVATE/{suffix}"), &apfs));
                assert!(is_ignored(&format!("private/{suffix}"), &exact));
                assert!(!is_ignored(&format!("PRIMATELY/{suffix}"), &apfs));
                assert!(!is_ignored(&format!("primately/{suffix}"), &exact));
            } else if pattern == "*.key" {
                assert!(is_ignored(&format!("d{separator}x/APP.KEY"), &apfs));
                assert!(is_ignored(&format!("d{separator}x/app.key"), &exact));
            } else if pattern == "a/**/private" {
                assert!(is_ignored(
                    &format!("A/x{separator}y/PRIVATE/{suffix}"),
                    &apfs
                ));
                assert!(is_ignored(
                    &format!("a/x{separator}y/private/{suffix}"),
                    &exact
                ));
            } else {
                assert!(is_ignored(
                    &format!("d{separator}x/PRIVATE/{suffix}"),
                    &apfs
                ));
                assert!(is_ignored(
                    &format!("d{separator}x/private/{suffix}"),
                    &exact
                ));
            }
        }
    }
}

/// Pruning monotonicity: whenever a directory path matches an ignore pattern,
/// every descendant beneath it matches too — even with line terminators in
/// either the directory or the descendant tail.
#[test]
fn any_matched_directory_implies_every_descendant_is_matched() {
    let mut rng = Rng(0x517C_C1B7_2722_0A95);
    let tails = [
        "x",
        "a\nb",
        "a\rb",
        "a\u{2028}b",
        "a\u{2029}b",
        "sub\n/leaf\r",
    ];
    let mut checked = 0u64;
    for _ in 0..3_000 {
        let pattern = random_pattern(&mut rng);
        let set = IgnoreSet::explicit(None, vec![pattern.clone()]);
        for _ in 0..16 {
            let dir = path_from_pattern(&mut rng, &pattern);
            if dir.is_empty() || !is_ignored(&dir, &set) {
                continue;
            }
            for tail in tails {
                let child = format!("{dir}/{tail}");
                assert!(
                    is_ignored(&child, &set),
                    "pattern {pattern:?} matched {dir:?} but missed descendant {child:?}"
                );
                checked += 1;
            }
        }
    }
    assert!(checked >= 50_000, "too few monotonicity checks: {checked}");
}

/// Differential invariance check against the frozen `dc2f03c1` matcher in both
/// exact and APFS modes over tricky literals (`ß`/`SS`, `é`/`e\u{301}`, case
/// variants, NEL, `! [ ] \ ?`, emoji) and `*` / `**` / `***` / anchored /
/// trailing-slash patterns:
/// (a) identical answers on names without line terminators;
/// (b) the new matcher accepts everything the frozen matcher accepted on names
///     with line terminators;
/// (c) whenever a directory matches, every descendant matches (exact and APFS).
#[test]
fn matches_legacy_dc2f03c1_matcher_invariance_in_exact_and_apfs_modes() {
    const TRICKY_TOKENS: [&str; 20] = [
        "a", "A", "b", "B", "ß", "SS", "ss", "é", "e\u{301}", "É", "E\u{301}", "\u{0085}", "!",
        "[", "]", "\\", "?", ".", "-", "😀",
    ];
    const PREFIXES_PLAIN: [&str; 5] = ["x/", "A/b/", "é/", "e\u{301}/", "\u{0085}/"];
    const PREFIXES_TERM: [&str; 4] = ["d\nx/", "d\rx/", "d\u{2028}x/", "d\u{2029}x/"];
    const TAILS_PLAIN: [&str; 4] = ["/y", "/A/b", "/é", "/\u{0085}"];
    const TAILS_TERM: [&str; 4] = ["/a\nb", "/a\rb", "/a\u{2028}b", "/a\u{2029}b"];
    const DESCENDANT_TAILS: [&str; 5] = ["x", "a\nb", "a\rb", "a\u{2028}b", "a\u{2029}b"];

    fn twist_for_apfs(rng: &mut Rng, s: &str) -> String {
        match rng.below(5) {
            0 => s.replace('é', "e\u{301}").replace('a', "A"),
            1 => s.replace("e\u{301}", "É").replace('b', "B"),
            2 => s.replace('ß', "SS").replace('A', "a"),
            3 => s.replace("SS", "ß").replace('B', "b"),
            _ => s.to_string(),
        }
    }

    fn random_tricky_pattern(rng: &mut Rng) -> String {
        let mut out = String::new();
        if rng.below(4) == 0 {
            out.push('/');
        }
        if rng.below(12) == 0 {
            out.push('/');
        }
        for _ in 0..rng.below(7) {
            match rng.below(10) {
                0 | 1 => out.push('*'),
                2 => out.push_str("**"),
                3 => out.push('/'),
                4 => out.push_str("***"),
                _ => out.push_str(rng.pick(&TRICKY_TOKENS)),
            }
        }
        if rng.below(4) == 0 {
            out.push('/');
        }
        out
    }

    fn random_tricky_path(rng: &mut Rng, with_terminator: bool) -> String {
        let mut out = String::new();
        let segments = 1 + rng.below(4);
        for i in 0..segments {
            if i > 0 {
                out.push('/');
            }
            for _ in 0..1 + rng.below(4) {
                out.push_str(rng.pick(&TRICKY_TOKENS));
            }
        }
        if with_terminator {
            let term = rng.pick(&LINE_TERMINATORS);
            match rng.below(3) {
                0 => out = format!("p{term}q/{out}"),
                1 => out = format!("{out}/x{term}y"),
                _ => out.push(term),
            }
        }
        out
    }

    fn derived_tricky_path(rng: &mut Rng, pattern: &str, with_terminator: bool) -> String {
        let mut out = String::new();
        if with_terminator && rng.below(2) == 0 {
            out.push_str(rng.pick(&PREFIXES_TERM));
        } else if rng.below(2) == 0 {
            out.push_str(rng.pick(&PREFIXES_PLAIN));
        }
        for c in pattern.trim_start_matches('/').chars() {
            if c == '*' {
                for _ in 0..rng.below(3) {
                    if with_terminator && rng.below(3) == 0 {
                        out.push(rng.pick(&LINE_TERMINATORS));
                    } else {
                        out.push_str(rng.pick(&TRICKY_TOKENS));
                    }
                }
            } else {
                out.push(c);
            }
        }
        if with_terminator && rng.below(2) == 0 {
            out.push_str(rng.pick(&TAILS_TERM));
        } else if rng.below(2) == 0 {
            out.push_str(rng.pick(&TAILS_PLAIN));
        }
        let mut out = twist_for_apfs(rng, &out);
        if with_terminator && !out.chars().any(|c| LINE_TERMINATORS.contains(&c)) {
            out.push_str(rng.pick(&TAILS_TERM));
        }
        out
    }

    let policy = checkpoint_fs::apfs::ApfsNamePolicy::CONSERVATIVE;
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    let (mut plain_checked, mut term_checked) = (0u64, 0u64);
    let (mut exact_plain_hits, mut apfs_plain_hits) = (0u64, 0u64);
    let (mut exact_newly_accepted, mut apfs_newly_accepted) = (0u64, 0u64);
    let (mut exact_desc_checked, mut apfs_desc_checked) = (0u64, 0u64);

    for _ in 0..600 {
        let pattern = random_tricky_pattern(&mut rng);
        let new_exact_set = IgnoreSet::explicit(None, vec![pattern.clone()]);
        let new_apfs_set = new_exact_set.clone().for_apfs(policy);
        let old_exact_compiled = legacy_matcher::Compiled::new(&pattern);
        let old_apfs_compiled = legacy_matcher::Compiled::for_apfs(&pattern, policy);

        // (a) Names without line terminators: exact and APFS results must be identical.
        for i in 0..16 {
            let path = if i < 8 {
                random_tricky_path(&mut rng, false)
            } else {
                derived_tricky_path(&mut rng, &pattern, false)
            };
            debug_assert!(!path.chars().any(|c| LINE_TERMINATORS.contains(&c)));

            let new_exact = is_ignored(&path, &new_exact_set);
            let old_exact = old_exact_compiled.matches(&path);
            assert_eq!(
                new_exact, old_exact,
                "exact ordinary-path divergence: pattern {pattern:?} vs path {path:?}"
            );

            let new_apfs = is_ignored(&path, &new_apfs_set);
            let old_apfs = old_apfs_compiled.matches(&legacy_matcher::apfs_path(policy, &path));
            assert_eq!(
                new_apfs, old_apfs,
                "APFS ordinary-path divergence: pattern {pattern:?} vs path {path:?}"
            );

            plain_checked += 1;
            exact_plain_hits += u64::from(new_exact);
            apfs_plain_hits += u64::from(new_apfs);

            // (c) Descendant closure from matched ordinary directories.
            if !path.is_empty() && new_exact {
                for tail in DESCENDANT_TAILS {
                    let child = format!("{path}/{tail}");
                    assert!(
                        is_ignored(&child, &new_exact_set),
                        "exact: pattern {pattern:?} matched {path:?} but missed {child:?}"
                    );
                    exact_desc_checked += 1;
                }
            }
            if !path.is_empty() && new_apfs {
                for tail in DESCENDANT_TAILS {
                    let child = format!("{path}/{tail}");
                    assert!(
                        is_ignored(&child, &new_apfs_set),
                        "APFS: pattern {pattern:?} matched {path:?} but missed {child:?}"
                    );
                    apfs_desc_checked += 1;
                }
            }
        }

        // (b) Names with line terminators: new matcher accepts everything old did.
        for i in 0..16 {
            let path = if i < 8 {
                random_tricky_path(&mut rng, true)
            } else {
                derived_tricky_path(&mut rng, &pattern, true)
            };
            debug_assert!(path.chars().any(|c| LINE_TERMINATORS.contains(&c)));

            let new_exact = is_ignored(&path, &new_exact_set);
            let old_exact = old_exact_compiled.matches(&path);
            if old_exact {
                assert!(
                    new_exact,
                    "exact regression on terminator path: pattern {pattern:?} vs path {path:?}"
                );
            } else if new_exact {
                exact_newly_accepted += 1;
            }

            let new_apfs = is_ignored(&path, &new_apfs_set);
            let old_apfs = old_apfs_compiled.matches(&legacy_matcher::apfs_path(policy, &path));
            if old_apfs {
                assert!(
                    new_apfs,
                    "APFS regression on terminator path: pattern {pattern:?} vs path {path:?}"
                );
            } else if new_apfs {
                apfs_newly_accepted += 1;
            }

            // (c) Descendant closure from matched terminator-bearing directories.
            if !path.is_empty() && new_exact {
                for tail in DESCENDANT_TAILS {
                    let child = format!("{path}/{tail}");
                    assert!(
                        is_ignored(&child, &new_exact_set),
                        "exact: pattern {pattern:?} matched {path:?} but missed {child:?}"
                    );
                    exact_desc_checked += 1;
                }
            }
            if !path.is_empty() && new_apfs {
                for tail in DESCENDANT_TAILS {
                    let child = format!("{path}/{tail}");
                    assert!(
                        is_ignored(&child, &new_apfs_set),
                        "APFS: pattern {pattern:?} matched {path:?} but missed {child:?}"
                    );
                    apfs_desc_checked += 1;
                }
            }

            term_checked += 1;
        }
    }

    assert_eq!(plain_checked, 9_600);
    assert_eq!(term_checked, 9_600);
    assert!(
        exact_plain_hits > 500 && exact_plain_hits < plain_checked - 500,
        "non-trivial exact ordinary sample: {exact_plain_hits}/{plain_checked}"
    );
    assert!(
        apfs_plain_hits > 500 && apfs_plain_hits < plain_checked - 500,
        "non-trivial APFS ordinary sample: {apfs_plain_hits}/{plain_checked}"
    );
    assert!(
        exact_newly_accepted > 100 && apfs_newly_accepted > 100,
        "terminator fixes must be exercised (exact={exact_newly_accepted}, apfs={apfs_newly_accepted})"
    );
    assert!(
        exact_desc_checked > 5_000 && apfs_desc_checked > 5_000,
        "descendant closure must be exercised (exact={exact_desc_checked}, apfs={apfs_desc_checked})"
    );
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
const ALPHABET: [char; 18] = [
    'a', 'b', 'a', 'b', '.', '-', '!', '[', ']', '\\', '?', 'é', '\n', '\u{2028}', '\u{2029}', 'x',
    '\r', '😀',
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
        "ls\u{2028}mid",
        "ps\u{2029}",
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
