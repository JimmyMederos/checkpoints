use super::{exact_ignore_line, ignore_matches, in_selection, is_ignored, parse_ignore, IgnoreSet};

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
/// every descendant beneath it matches too, in exact and APFS comparison, even
/// with line terminators in either the directory or the descendant tail.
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
    let mut checked = [0u64; 2];
    for _ in 0..3_000 {
        let pattern = random_pattern(&mut rng);
        let exact = IgnoreSet::explicit(None, vec![pattern.clone()]);
        let apfs = exact
            .clone()
            .for_apfs(checkpoint_fs::apfs::ApfsNamePolicy::CONSERVATIVE);
        for _ in 0..16 {
            let dir = path_from_pattern(&mut rng, &pattern);
            for (set, checked) in [&exact, &apfs].into_iter().zip(&mut checked) {
                if dir.is_empty() || !is_ignored(&dir, set) {
                    continue;
                }
                for tail in tails {
                    let child = format!("{dir}/{tail}");
                    assert!(
                        is_ignored(&child, set),
                        "pattern {pattern:?} matched {dir:?} but missed descendant {child:?}"
                    );
                    *checked += 1;
                }
            }
        }
    }
    assert!(
        checked.iter().all(|n| *n >= 50_000),
        "too few monotonicity checks: {checked:?}"
    );
}

/// The APFS comparison folds case and normalization in literals and around
/// wildcards; the exact comparison does neither.
#[test]
fn apfs_comparison_folds_names_where_exact_does_not() {
    for (pattern, path) in [
        ("Build", "src/bUILD/x"),
        ("/caf\u{e9}", "CAFE\u{301}/menu"),
        ("*.\u{c9}t\u{e9}", "x/a.e\u{301}te\u{301}"),
        ("stra\u{df}e*", "STRASSE1"),
        ("a/**/\u{c9}", "A/x/y/e\u{301}/z"),
    ] {
        let exact = IgnoreSet::explicit(None, vec![pattern.to_string()]);
        let apfs = exact
            .clone()
            .for_apfs(checkpoint_fs::apfs::ApfsNamePolicy::CONSERVATIVE);
        assert!(!is_ignored(path, &exact), "{pattern:?} vs {path:?}");
        assert!(is_ignored(path, &apfs), "{pattern:?} vs {path:?}");
        assert!(!is_ignored("other/name", &apfs), "{pattern:?}");
    }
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

#[test]
fn a_utf8_signature_cannot_disable_the_first_rule_or_comment() {
    let ignore = IgnoreSet::from_text("\u{feff}private.txt\r\nsub/\u{feff}file\n");
    assert!(is_ignored("private.txt", &ignore));
    assert!(is_ignored("sub/\u{feff}file", &ignore));
    assert!(!is_ignored("sub/file", &ignore));
    assert_eq!(parse_ignore("\u{feff}# header\n.env"), vec![".env"]);
}
