//! Attributes and configuration that change what a checkout writes: such a
//! tree is git's to write, and a harmless one keeps the fast path.

use super::*;

/// Prepares a repository for one case.
type Setup = dyn Fn(&World);

/// Each conversion `git checkout` would apply takes the slow path, and the
/// result is still exactly git's.
#[test]
fn checkout_conversions_take_the_git_path_and_stay_exact() {
    let cases: &[(&str, &Setup)] = &[
        ("crlf-attribute", &|w: &World| {
            write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
            write(&w.proj(), "lines.txt", "a\nb\n");
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
        }),
        ("ident", &|w: &World| {
            write(&w.proj(), "sub/.gitattributes", "*.c ident\n");
            write(&w.proj(), "sub/x.c", "/* $Id$ */\n");
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "ident"]);
        }),
        ("autocrlf", &|w: &World| {
            w.git(&w.proj(), &["config", "core.autocrlf", "true"]);
        }),
        ("info-attributes-filter", &|w: &World| {
            write(&w.proj(), ".git/info/attributes", "*.md filter=upper\n");
            w.git(&w.proj(), &["config", "filter.upper.smudge", "tr a-z A-Z"]);
            w.git(&w.proj(), &["config", "filter.upper.clean", "tr A-Z a-z"]);
        }),
        ("global-attributes", &|w: &World| {
            write(
                &w.base.join("home"),
                ".config/git/attributes",
                "*.rs filter=lfs\n",
            );
        }),
    ];
    for (tag, setup) in cases {
        let w = World::new(tag);
        setup(&w);
        let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
        let doc = w.new_ws(&["slow"]);
        assert_eq!(method(&doc), "git", "{tag}: {doc:?}");
        assert!(
            !text(&doc, &["fallback_reason"]).is_empty(),
            "{tag}: the output says why"
        );
        let ws = w.ws("slow");
        if *tag == "global-attributes" {
            // git itself cannot run the (absent) lfs filter: compare bytes
            // only where it wrote them.
            assert!(ws.join("src/main.rs").exists());
            continue;
        }
        assert_eq!(snapshot(&ws), w.git_checkout_snapshot(&commit), "{tag}");
        assert_eq!(w.git(&ws, &["status", "--porcelain"]), "", "{tag}");
        let out = w.ckpt(&["ws", "list", "--json"]);
        assert!(out.stdout.contains("\"slow\""), "{tag}");
    }
}

#[test]
fn harmless_attributes_keep_the_fast_path() {
    let w = World::new("harmless");
    write(
        &w.proj(),
        "crates/x/.gitattributes",
        "src/** text eol=lf\n*.md text eol=lf\n# a comment\n*.png binary\n*.rs diff=rust\n",
    );
    write(&w.proj(), "crates/x/src/lib.rs", "pub fn x() {}\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "pins"]);
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    let doc = w.new_ws(&["pinned", "--no-sync"]);
    assert_eq!(method(&doc), "fast", "{doc:?}");
    assert_exact(&w, &w.ws("pinned"), &commit);
}

/// `core.autocrlf=true` (what Git for Windows ships) converts only the paths
/// whose attributes leave their line endings undecided. A project that pins
/// every path keeps the fast path; one path it does not pin, or no attributes
/// at all, is git's to write.
#[test]
fn autocrlf_true_is_judged_by_the_paths_attributes() {
    let cases: &[(&str, &str, &str)] = &[
        ("pinned", "* text=auto eol=lf\n*.png binary\n", "fast"),
        ("unset", "* -text\n", "fast"),
        ("crlf-input", "* crlf=input\n", "fast"),
        ("partly", "*.rs text=auto eol=lf\n", "git"),
        ("text-only", "* text=auto\n", "git"),
        ("none", "", "git"),
        // `check-attr` prints `unset` for these as for `-text`, but git
        // converts them (PR #171 review, finding 1).
        ("spelled-unset", "* text=unset\n", "git"),
        ("spelled-crlf-unset", "* crlf=unset\n", "git"),
        ("spelled-unset-then-crlf", "* text=unset crlf\n", "git"),
        (
            "macro-spelled-unset",
            "[attr]mybin text=unset\n* mybin\n",
            "git",
        ),
        // ... and keeps these as they are.
        ("binary", "* binary\n", "fast"),
        ("minus-crlf", "* -crlf\n", "fast"),
        (
            "spelled-unset-crlf-input",
            "* text=unset crlf=input\n",
            "fast",
        ),
    ];
    for (tag, attributes, want) in cases {
        let w = World::new(&format!("autocrlf-{tag}"));
        let proj = w.proj();
        write(&proj, ".gitattributes", attributes);
        write(&proj, "notes.txt", "one\ntwo\n");
        w.git(&proj, &["add", "-A"]);
        w.git(&proj, &["commit", "-q", "-m", tag]);
        w.git(&proj, &["config", "core.autocrlf", "true"]);
        let commit = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
        // The preview (`--source`, or its own index) agrees with the run.
        let out = w.ckpt(&["ws", "new", "dry", "--dry-run", "--json"]);
        assert_eq!(out.code, 0, "{tag}: {}{}", out.stdout, out.stderr);
        assert_eq!(text(&out.json(), &["method"]), *want, "{tag}: dry run");
        let doc = w.new_ws(&["agent", "--no-sync"]);
        assert_eq!(method(&doc), *want, "{tag}: {doc:?}");
        let ws = w.ws("agent");
        assert_eq!(snapshot(&ws), w.git_checkout_snapshot(&commit), "{tag}");
        assert_eq!(w.git(&ws, &["status", "--porcelain"]), "", "{tag}");
        if *want == "git" {
            let why = text(&doc, &["fallback_reason"]);
            assert!(why.contains("core.autocrlf"), "{tag}: {why}");
        }
    }
}

/// A tree whose `.gitattributes` are `attributes`, with `settings` set in
/// the project after the commit: `ws new` leaves it to git, says `why`, and
/// writes what `git worktree add` writes.
fn left_to_git(tag: &str, attributes: &str, settings: &[(&str, &str)], why: &str) {
    let w = World::new(tag);
    let proj = w.proj();
    write(&proj, ".gitattributes", attributes);
    write(&proj, "notes.txt", "one\ntwo\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", tag]);
    for (key, value) in settings {
        w.git(&proj, &["config", key, value]);
    }
    let commit = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
    let doc = w.new_ws(&["agent", "--no-sync"]);
    assert_eq!(method(&doc), "git", "{tag}: {doc:?}");
    let said = text(&doc, &["fallback_reason"]);
    assert!(said.contains(why), "{tag}: {said}");
    assert_eq!(
        snapshot(&w.ws("agent")),
        w.git_checkout_snapshot(&commit),
        "{tag}"
    );
}

/// `core.autocrlf=2` is true to git (an integer), and a value this check does
/// not spell is never guessed at (PR #171 review, finding 2).
#[test]
fn a_core_autocrlf_this_check_does_not_spell_is_left_to_git() {
    left_to_git(
        "autocrlf-2",
        "* -text\n",
        &[("core.autocrlf", "2")],
        "core.autocrlf",
    );
}

/// A filter driver named `unset` runs for `filter=unset`, which `check-attr`
/// cannot tell from `-filter` (PR #171 review, finding 3; as `ws verify`).
#[test]
fn a_filter_driver_named_like_a_state_is_left_to_git() {
    left_to_git(
        "filter-unset",
        "* -text filter=unset\n",
        &[
            ("core.autocrlf", "true"),
            ("filter.unset.smudge", "tr a-z A-Z"),
        ],
        "filter driver is named `unset`",
    );
}
