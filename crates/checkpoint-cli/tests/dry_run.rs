//! Preview and refusal paths leave the project, Git metadata, workspaces and store intact.
#![cfg(target_os = "linux")]

#[path = "cli/ws_new_support.rs"]
mod ws_new_support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use checkpoint_format::{parse_json, sha256_hex, JsonValue};
use ws_new_support::World;
use ws_sandbox::{get, json, text, Sandbox};

#[derive(Debug, PartialEq, Eq)]
enum Contents {
    Directory,
    File(String),
    Link(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    contents: Contents,
    mode: u32,
    modified: (i64, i64),
}

fn snapshot(root: &Path) -> Vec<Entry> {
    fn walk(root: &Path, path: &Path, entries: &mut Vec<Entry>) {
        let meta = fs::symlink_metadata(path).unwrap();
        let contents = if meta.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &entry.unwrap().path(), entries);
            }
            Contents::Directory
        } else if meta.is_symlink() {
            Contents::Link(fs::read_link(path).unwrap())
        } else {
            Contents::File(sha256_hex(&fs::read(path).unwrap()))
        };
        entries.push(Entry {
            path: path.strip_prefix(root).unwrap().to_owned(),
            contents,
            mode: meta.mode(),
            // Directory mtime also catches scratch entries created and removed.
            modified: (meta.mtime(), meta.mtime_nsec()),
        });
    }

    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

fn unchanged(root: &Path, before: &[Entry], args: &[&str]) {
    let after = snapshot(root);
    assert!(
        after == before,
        "{args:?} changed the tree or the store\nfirst differing entry: {:?}\nentry counts: {} before, {} after",
        before.iter().zip(&after).find(|(a, b)| a != b),
        before.len(),
        after.len(),
    );
}

#[derive(Clone, Copy)]
enum Expected<'a> {
    Refusal(&'a str),
    Preview(&'a str, JsonValueCheck),
}

#[derive(Clone, Copy)]
enum JsonValueCheck {
    Present,
    Bool(bool),
}

fn check(
    root: &Path,
    args: &[&str],
    want: Expected<'_>,
    run: impl FnOnce() -> (i32, String, String),
) {
    let before = snapshot(root);
    let (code, stdout, stderr) = run();
    unchanged(root, &before, args);
    let doc = parse_json(&stdout).unwrap_or_else(|err| panic!("{args:?}: {err}: {stdout}{stderr}"));
    match want {
        Expected::Refusal(expected) => {
            assert_eq!(code, 2, "{args:?}: {stdout}{stderr}");
            assert_eq!(text(&doc, &["code"]), expected, "{args:?}");
        }
        Expected::Preview(key, check) => {
            assert_eq!(code, 0, "{args:?}: {stdout}{stderr}");
            let value = get(&doc, &[key]);
            if let JsonValueCheck::Bool(expected) = check {
                assert_eq!(value, &JsonValue::Bool(expected), "{args:?}");
            }
        }
    }
}

fn check_sandbox(sb: &Sandbox, args: &[&str], want: Expected<'_>) {
    check(&sb.0, args, want, || {
        let out = sb.ckpt(args);
        (out.code, out.stdout, out.stderr)
    });
}

#[test]
fn inline_booleans_exit_two_before_changing_anything() {
    let sb = Sandbox::new("inline-booleans");
    for args in [
        &["gc", "--yes=false", "--json"][..],
        &["gc", "--yes=true", "--json"],
        &["gc", "--yes=0", "--json"],
        &["gc", "--yes=", "--json"],
        &["delete", "main", "--force=false", "--json"],
        &["upgrade", "--repack", "--dry-run=", "--json"],
    ] {
        check_sandbox(&sb, args, Expected::Refusal("cli/usage"));
    }
}

#[test]
fn mutating_commands_preview_or_refuse_without_writing() {
    use Expected::{Preview, Refusal};
    use JsonValueCheck::{Bool, Present};

    let sb = Sandbox::new("dry-runs");
    check_sandbox(
        &sb,
        &[
            "ws",
            "reclaim",
            "--stale",
            "--released-only",
            "--dry-run",
            "--json",
        ],
        Preview("dry_run", Bool(true)),
    );
    let ready = sb.tree("ready");
    sb.adopt(&ready);
    let parked = sb.tree("parked");
    let id = sb.adopt(&parked);
    let reclaimed = sb.ckpt(&["ws", "reclaim", "parked", "--yes"]);
    assert_eq!(
        reclaimed.code, 0,
        "{}{}",
        reclaimed.stdout, reclaimed.stderr
    );
    assert!(!parked.exists());
    assert!(!sb
        .store()
        .join("workspaces")
        .join(format!(".restore-{id}.lock"))
        .exists());
    fs::write(sb.project().join("README.md"), "unsaved changes\n").unwrap();

    let cases: &[(&[&str], Expected<'_>)] = &[
        (
            &["load", "main", "--dry-run"],
            Preview("dry_run", Bool(true)),
        ),
        (
            &["take", "main", "--dry-run", "--", "README.md"],
            Preview("dry_run", Bool(true)),
        ),
        (
            &["restore-files", "main", "--dry-run"],
            Preview("dry_run", Bool(true)),
        ),
        (
            &["restore", "main", "--dry-run"],
            Preview("would_apply", Present),
        ),
        (&["gc", "--dry-run"], Preview("consented", Bool(false))),
        (&["upgrade", "--dry-run"], Preview("dry_run", Bool(true))),
        (
            &["upgrade", "--repack", "--dry-run"],
            Preview("dry_run", Bool(true)),
        ),
        (
            &["ws", "reclaim", "ready", "--dry-run"],
            Preview("dry_run", Bool(true)),
        ),
        (
            &["ws", "reclaim", "ready", "--keep-branch", "--dry-run"],
            Preview("dry_run", Bool(true)),
        ),
        (
            &["ws", "restore", "parked", "--dry-run"],
            Preview("dry_run", Bool(true)),
        ),
        (
            &[
                "ws",
                "restore",
                "parked",
                "--files-only",
                "--to",
                "restore-destination",
                "--name",
                "other",
                "--dry-run",
            ],
            Preview("dry_run", Bool(true)),
        ),
    ];
    for (args, want) in cases {
        check_sandbox(&sb, &[&["--json"], *args].concat(), *want);
    }

    let rejected: &[&[&str]] = &[
        &["gc", "--dry-run", "--yes"],
        &["load", "main", "--dry-run", "--yes"],
        &["take", "main", "--dry-run", "--yes", "--", "README.md"],
        &["restore-files", "main", "--dry-run", "--yes"],
        &["ws", "reclaim", "ready", "--dry-run", "--yes"],
        &["ws", "reclaim", "--stale", "--dry-run", "--yes"],
        &["ws", "reclaim", "--stale", "--purge-only", "--dry-run"],
        &["ws", "reclaim", "ready", "--purge-only", "--yes"],
        &["ws", "reclaim", "ready", "--released-only", "--yes"],
        &["ws", "reclaim", "ready", "--idle", "24h", "--dry-run"],
        &["ws", "reclaim", "ready", "--grace", "24h", "--dry-run"],
        &["ws", "reclaim", "ready", "--sudo-scan", "--dry-run"],
        &["ws", "reclaim", "--stale", "--keep-branch", "--dry-run"],
        &["ws", "reclaim", "--stale", "--move-back", "--dry-run"],
        &["ws", "reclaim", "--stale", "--move-back", "--yes"],
        &["ws", "reclaim", "parked", "--move-back", "--dry-run"],
        &["ws", "restore", "parked", "--dry-run", "--yes"],
        &["ws", "restore", "parked", "--abandon", "--dry-run"],
    ];
    for args in rejected {
        check_sandbox(&sb, &[&["--json"], *args].concat(), Refusal("cli/usage"));
    }

    // Verbs with no dry-run flag keep the existing per-verb refusal.
    for args in [
        &["init"][..],
        &["save"],
        &["fork", "main", "side"],
        &["delete", "main"],
        &["overwrite", "main", "side"],
        &["undo"],
        &["redo"],
        &["materialize", "main", "out"],
        &["prove", "main", "--into", "proof"],
        &["ws", "adopt", "other"],
        &["ws", "save", "ready"],
        &["ws", "release", "ready"],
        &["ws", "run", "ready"],
        &["ws", "verify", "ready"],
    ] {
        check_sandbox(
            &sb,
            &[&["--json", "--dry-run"], args].concat(),
            Refusal("cli/unknown-flag"),
        );
    }
}

#[test]
fn file_recovery_dry_runs_preview_without_touching_the_interrupted_operation() {
    use Expected::{Preview, Refusal};
    use JsonValueCheck::Bool;
    let verbs: &[(&str, &[&str])] = &[
        ("load", &[]),
        ("take", &["--", "README.md"]),
        ("restore-files", &[]),
    ];
    for (verb, operands) in verbs {
        let sb = Sandbox::new(verb);
        fs::write(sb.project().join("README.md"), "unsaved changes\n").unwrap();
        let args = [&[*verb, "main", "--yes", "--confirm-unusual"][..], operands].concat();
        let crash = sb.ckpt_crash("restore:rescued-nothing-deleted", &args);
        assert!(
            crash
                .stdout
                .contains("CRASH-POINT restore:rescued-nothing-deleted"),
            "{verb}: {}{}",
            crash.stdout,
            crash.stderr
        );
        for mode in ["--continue", "--abort"] {
            check_sandbox(
                &sb,
                &[verb, mode, "--dry-run", "--json"],
                Preview("dry_run", Bool(true)),
            );
            check_sandbox(
                &sb,
                &[verb, mode, "--dry-run", "--yes", "--json"],
                Refusal("cli/usage"),
            );
        }
    }
}

#[test]
fn workspace_creation_only_previews_fresh_runs_and_keeps_inline_paths() {
    use Expected::{Preview, Refusal};
    use JsonValueCheck::Bool;

    let w = World::new("dry-runs");
    // A dirty attributes file must not affect the chosen commit's plan.
    fs::write(w.proj().join(".gitattributes"), "*.md text eol=crlf\n").unwrap();
    let target = w.base.join("custom=path");
    let path_flag = format!("--path={}", target.display());
    let args = ["ws", "new", "fresh", "--dry-run", "--json", &path_flag];
    check(&w.base, &args, Preview("dry_run", Bool(true)), || {
        let out = w.ckpt(&args);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(ws_new_support::text(&out.json(), &["method"]), "fast");
        assert_eq!(
            ws_new_support::text(&out.json(), &["target"]),
            target.to_str().unwrap()
        );
        (out.code, out.stdout, out.stderr)
    });

    let crash = w.ckpt_crash("ws-new:intent-recorded", &["ws", "new", "interrupted"]);
    assert!(crash.stdout.contains("CRASH-POINT ws-new:intent-recorded"));
    for args in [
        &[
            "ws",
            "new",
            "interrupted",
            "--continue",
            "--dry-run",
            "--json",
        ][..],
        &[
            "ws",
            "new",
            "interrupted",
            "--abandon",
            "--dry-run",
            "--json",
        ],
        &["ws", "new", "fresh", "--recycle", "--dry-run", "--json"],
        &[
            "ws",
            "new",
            "fresh",
            "--recycle-from",
            "old",
            "--dry-run",
            "--json",
        ],
        &[
            "ws",
            "new",
            "fresh",
            "--sync",
            "--no-sync",
            "--dry-run",
            "--json",
        ],
        &[
            "ws",
            "new",
            "fresh",
            "--branch",
            "named",
            "--detach",
            "--dry-run",
            "--json",
        ],
    ] {
        check(&w.base, args, Refusal("cli/usage"), || {
            let out = w.ckpt(args);
            (out.code, out.stdout, out.stderr)
        });
    }
}

#[test]
fn a_save_records_the_entire_inline_message() {
    let sb = Sandbox::new("inline-messages");
    fs::write(sb.project().join("README.md"), "changed\n").unwrap();
    let saved = sb.ckpt(&["save", "--message=a=b"]);
    assert_eq!(saved.code, 0, "{}{}", saved.stdout, saved.stderr);
    let out = sb.ckpt(&["log", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    let latest = &get(&doc, &["entries"]).as_array().unwrap()[0];
    assert_eq!(text(latest, &["message"]), "a=b");
}
