//! Preview and refusal paths leave the project, Git metadata, workspaces and store intact.
#![cfg(target_os = "linux")]

#[path = "cli/dry_run_snapshot.rs"]
mod dry_run_snapshot;
#[path = "cli/ws_new_support.rs"]
mod ws_new_support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use checkpoint_format::{parse_json, JsonValue};
use dry_run_snapshot::{snapshot, unchanged};
use ws_new_support::World;
use ws_sandbox::{get, json, text, Sandbox};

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
fn workspace_creation_previews_keep_inline_paths_and_refuse_interrupted_runs() {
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

#[test]
fn stale_preview_judges_a_registered_workspace_without_writing() {
    let sb = Sandbox::new("stale-preview");
    let tree = sb.tree("agent");
    let id = sb.adopt(&tree);
    let args = ["ws", "reclaim", "--stale", "--dry-run", "--json"];
    let before = snapshot(&sb.0);
    let out = sb.ckpt(&args);
    unchanged(&sb.0, &before, &args);
    // Ambient processes may be uninspectable. That still produces a preview.
    assert!(matches!(out.code, 0 | 3), "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(get(&doc, &["dry_run"]), &JsonValue::Bool(true));
    let rows = get(&doc, &["workspaces"]).as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(text(&rows[0], &["workspace", "workspace_id"]), id);
    assert!(get(&rows[0], &["verdict"]).as_str().is_some());
}

#[test]
fn git_2_39_preview_checks_committed_attributes_with_a_private_index() {
    let w = World::new("old-git-preview");
    let project = w.proj();
    let attributes = project.join(".gitattributes");
    fs::write(&attributes, "*.md text eol=crlf\n").unwrap();
    w.git(&project, &["add", ".gitattributes"]);
    w.git(&project, &["commit", "-qm", "checkout uses CRLF"]);
    fs::write(&attributes, "*.md text eol=lf\n").unwrap();
    w.git(&project, &["config", "core.splitIndex", "true"]);

    let path = std::env::var_os("PATH").unwrap();
    let real_git = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    let bin = w.base.join("bin");
    let tmp = w.base.join("tmp");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&tmp).unwrap();
    let stub = bin.join("git");
    fs::write(
        &stub,
        r#"#!/bin/sh
for arg do
    case "$arg" in
        --version) printf 'git version 2.39.5\n'; exit 0 ;;
        --source=*) exit 2 ;;
        read-tree|check-attr)
            case "${GIT_INDEX_FILE:-}" in "$TMPDIR/"*/index) ;; *) exit 3 ;; esac
            test "$(stat -c %a "$(dirname "$GIT_INDEX_FILE")")" = 700 || exit 4
            break
            ;;
    esac
done
exec "$CKPT_TEST_REAL_GIT" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)))
        .unwrap()
        .into_string()
        .unwrap();
    let args = ["ws", "new", "agent", "--dry-run", "--json"];
    for (temp, expected_reason) in [
        (tmp.as_path(), "eol=crlf"),
        (
            project.join(".git").as_path(),
            "the system temp directory is inside",
        ),
    ] {
        check(
            &project,
            &args,
            Expected::Preview("dry_run", JsonValueCheck::Bool(true)),
            || {
                let out = w.ckpt_env(
                    &[
                        ("PATH", path.clone()),
                        ("TMPDIR", temp.to_str().unwrap().to_string()),
                        ("CKPT_TEST_REAL_GIT", real_git.to_str().unwrap().to_string()),
                    ],
                    &args,
                );
                assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
                let doc = out.json();
                assert_eq!(ws_new_support::text(&doc, &["method"]), "git");
                let reason = ws_new_support::text(&doc, &["fallback_reason"]);
                assert!(reason.contains(expected_reason), "{reason}");
                (out.code, out.stdout, out.stderr)
            },
        );
    }
    assert!(fs::read_dir(tmp).unwrap().next().is_none());
    assert!(!w.base.join("proj.ws").exists());
}
