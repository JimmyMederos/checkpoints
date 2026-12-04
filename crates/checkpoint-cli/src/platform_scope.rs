//! What this build refuses because the platform's safety case is not made yet.
//!
//! Workspace verbs that free or replace directory trees (`ws reclaim`,
//! `ws restore`, `ws save`, `ws new --recycle`) lean on safeguards proven on
//! Linux only: mount and bind-mount detection, delete-through-handles with no
//! cross-mount guarantee, the rename-into-trash and resume protocol, git state
//! checks, the holder scan. On Windows those have not been reviewed against
//! junctions, sharing violations, case and 8.3 aliases or reserved names, so
//! they refuse there before they open a store, take a lock or read the tree.
//! Nothing is changed.
//!
//! What runs on Windows is the set that never deletes anything it did not
//! make itself in the same run: a plain `ws new` (it removes only the
//! staging it just made, a tree never placed), `ws list`, `ws status`,
//! `ws path`, `ws release` (a registry flag) and `ws verify` (it reads the
//! tree and syncs files; it never changes one). Everything else is refused,
//! so a verb added later is refused on Windows until it is listed here. So
//! are the `ws new` flags that recycle a tree, that resume or undo an
//! interrupted run (`--continue`, `--abandon`: they remove staging found by
//! name, and on Windows a directory's ACL is inherited, so the private
//! staging's mode does not keep another process from planting one there),
//! and `--sync` (Windows has no filesystem barrier to give it).
//!
//! The refusal is decided from the command line alone, ahead of store
//! discovery, so it cannot be skipped by a store that has workspaces in it or
//! a tree that carries a workspace marker.

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::args::ParsedArgs;

/// The refusal code for a verb this platform does not run yet. Exit 1, like
/// any refusal that is neither a usage error nor a cannot-tell.
pub const UNSUPPORTED_ON_PLATFORM: &str = "cli/unsupported-on-windows";

/// The `ws` subcommands Windows runs.
const WINDOWS_WS_SUBCOMMANDS: &[&str] = &["new", "list", "status", "path", "release", "verify"];

/// The `ws new` flags Windows refuses, each with why.
const WINDOWS_REFUSED_NEW_FLAGS: &[(&str, &str)] = &[
    (
        "recycle",
        "recycling replaces the files of an existing tree",
    ),
    (
        "recycle-from",
        "recycling replaces the files of an existing tree",
    ),
    ("sudo-scan", "it goes with --recycle"),
    ("no-fallback", "it goes with --recycle"),
    (
        "continue",
        "resuming an interrupted run removes staging it finds by name, and those checks \
         are proven on Linux only",
    ),
    (
        "abandon",
        "undoing an interrupted run removes staging it finds by name, and those checks \
         are proven on Linux only",
    ),
    (
        "sync",
        "Windows has no filesystem barrier, so the tree cannot be made durable",
    ),
];

/// `Err` when `parsed` is a workspace verb this platform does not run.
pub(crate) fn refuse_unsupported_verbs(parsed: &ParsedArgs) -> Result<(), CheckpointError> {
    refuse_unsupported_verbs_on(cfg!(windows), parsed)
}

/// The decision with the platform as an argument, so Linux can test the
/// Windows answer too.
pub(crate) fn refuse_unsupported_verbs_on(
    windows: bool,
    parsed: &ParsedArgs,
) -> Result<(), CheckpointError> {
    if !windows || parsed.command != "ws" {
        return Ok(());
    }
    let sub = parsed.positional.first().map(String::as_str);
    let (what, why, flag) = match sub {
        None => (
            "`ckpt ws`".to_string(),
            "workspace verbs delete or replace directory trees and those safety checks are \
             proven on Linux only",
            None,
        ),
        Some(sub) if !WINDOWS_WS_SUBCOMMANDS.contains(&sub) => (
            format!("`ckpt ws {sub}`"),
            "it deletes or replaces directory trees and those safety checks are proven on \
             Linux only",
            None,
        ),
        Some("new") => {
            let refused = WINDOWS_REFUSED_NEW_FLAGS
                .iter()
                .find(|(f, _)| parsed.flag_bool(f) || parsed.flag(f).is_some());
            match refused {
                Some((flag, why)) => (format!("`ckpt ws new --{flag}`"), *why, Some(*flag)),
                None => return Ok(()),
            }
        }
        Some(_) => return Ok(()),
    };
    Err(refusal(
        UNSUPPORTED_ON_PLATFORM,
        format!("{what} is not supported on Windows yet: {why}. Nothing was changed."),
        JsonObject::from([
            ("verb", JsonValue::from("ws")),
            ("subcommand", sub.map_or(JsonValue::Null, JsonValue::from)),
            ("flag", flag.map_or(JsonValue::Null, JsonValue::from)),
            ("platform", JsonValue::from("windows")),
            (
                "hint",
                JsonValue::from(
                    "on Windows, `ckpt ws new` (without --recycle, --continue, --abandon or \
                     --sync), `list`, `status`, `path` and `release` run; save and restore \
                     the project with `ckpt save`, `ckpt load` and `ckpt restore-files`; run \
                     the other workspace verbs on Linux",
                ),
            ),
        ]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::parse_args;

    fn parsed(words: &[&str]) -> ParsedArgs {
        let argv: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        parse_args(&argv).expect("parses")
    }

    #[test]
    fn verbs_that_delete_or_replace_trees_are_refused_on_windows() {
        for words in [
            &["ws"][..],
            &["ws", "adopt", "some-dir"],
            &["ws", "save", "name"],
            &["ws", "run", "name", "--", "true"],
            &["ws", "reclaim", "name", "--yes"],
            &["ws", "reclaim", "--stale"],
            &["ws", "restore", "name"],
            &["ws", "no-such-verb"],
        ] {
            let error = refuse_unsupported_verbs_on(true, &parsed(words)).unwrap_err();
            assert_eq!(error.code, UNSUPPORTED_ON_PLATFORM, "{words:?}");
            assert!(error.message.contains("not supported on Windows yet"));
            assert_eq!(crate::refusal::exit_code_for(error.code), 1);
        }
    }

    #[test]
    fn each_refused_ws_new_flag_is_refused_on_its_own() {
        // One flag at a time, so dropping any one of them from the list
        // fails here.
        for (flag, _) in WINDOWS_REFUSED_NEW_FLAGS {
            let words: Vec<String> = if *flag == "recycle-from" {
                vec![
                    "ws".into(),
                    "new".into(),
                    "a".into(),
                    format!("--{flag}"),
                    "b".into(),
                ]
            } else {
                vec!["ws".into(), "new".into(), "a".into(), format!("--{flag}")]
            };
            let error = refuse_unsupported_verbs_on(true, &parse_args(&words).expect("parses"))
                .unwrap_err();
            assert_eq!(error.code, UNSUPPORTED_ON_PLATFORM, "{flag}");
            assert!(
                error.message.contains(&format!("`ckpt ws new --{flag}`")),
                "{}",
                error.message
            );
        }
        let inline = parse_args(&[
            "ws".into(),
            "new".into(),
            "a".into(),
            "--recycle-from=b".into(),
        ]);
        if let Ok(inline) = inline {
            assert!(refuse_unsupported_verbs_on(true, &inline).is_err());
        }
    }

    #[test]
    fn create_only_verbs_run_on_windows() {
        for words in [
            &["ws", "new", "agent-1"][..],
            &["ws", "new", "agent-1", "--rev", "HEAD~1", "--detach"],
            &["ws", "new", "agent-1", "--branch", "b", "--path", "p"],
            &["ws", "new", "agent-1", "--dry-run", "--json"],
            &["ws", "new", "agent-1", "--threads", "4"],
            &["ws", "list"],
            &["ws", "list", "--json"],
            &["ws", "status"],
            &["ws", "status", "some-dir"],
            &["ws", "path", "agent-1"],
            &["ws", "release", "agent-1"],
            &["ws", "release", "agent-1", "--undo"],
        ] {
            assert!(
                refuse_unsupported_verbs_on(true, &parsed(words)).is_ok(),
                "{words:?}"
            );
        }
    }

    #[test]
    fn nothing_else_is_refused_and_other_platforms_are_untouched() {
        for words in [
            &["save"][..],
            &["load", "main"],
            &["restore-files", "main"],
            &["gc"],
            &["log"],
            &["diff"],
            &["init"],
        ] {
            assert!(refuse_unsupported_verbs_on(true, &parsed(words)).is_ok());
        }
        for words in [
            &["ws", "reclaim", "x"][..],
            &["ws", "new", "a", "--recycle"],
            &["ws", "new", "a", "--continue"],
            &["ws", "new", "a", "--sync"],
            &["ws", "adopt", "d"],
        ] {
            assert!(refuse_unsupported_verbs_on(false, &parsed(words)).is_ok());
        }
    }
}
