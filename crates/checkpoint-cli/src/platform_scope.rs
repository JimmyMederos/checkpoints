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
//! On macOS the descriptor backend is new, and the gate is an allow list of
//! whole verbs: `init`, `save` and the verbs that only read the store or the
//! tree (`heads`, `log`, `journal`, `show`, `graph`, `diff`, `size-report`,
//! `verify`, `ids`, `reachability`). Everything else refuses there, a verb
//! added later included: the verbs that write a checkpoint back into a
//! directory (`load`, `take`, `restore`, `restore-files`, `materialize`,
//! `prove`, which restores into scratch and judges the result) wait on one
//! APFS name-equivalence policy (NFC and NFD, both case rules) and directory
//! durability for deletions; every `ws` verb waits on those and on the
//! workspace safeguards; the verbs that change heads, the journal or the
//! store's objects (`fork`, `delete`, `overwrite`, `undo`, `redo`, `gc`,
//! `upgrade`) wait on their own macOS review.
//!
//! The refusal is decided from the command line alone, ahead of store
//! discovery, so it cannot be skipped by a store that has workspaces in it or
//! a tree that carries a workspace marker.

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::args::ParsedArgs;

/// The refusal code for a verb Windows does not run yet. Exit 1, like any
/// refusal that is neither a usage error nor a cannot-tell.
pub const UNSUPPORTED_ON_PLATFORM: &str = "cli/unsupported-on-windows";

/// The refusal code for a verb macOS does not run yet. Exit 1.
pub const UNSUPPORTED_ON_MACOS: &str = "cli/unsupported-on-macos";

/// The platform whose answer is wanted. Linux and any other platform have no
/// command-line gate (elsewhere the filesystem backend itself refuses with
/// `fs/platform-unavailable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Windows,
    MacOs,
    Other,
}

impl Platform {
    /// The platform this binary was built for.
    pub(crate) const CURRENT: Platform = if cfg!(windows) {
        Platform::Windows
    } else if cfg!(target_os = "macos") {
        Platform::MacOs
    } else {
        Platform::Other
    };
}

/// The verbs macOS runs: `init`, `save`, and the verbs that only read.
const MACOS_VERBS: &[&str] = &[
    "init",
    "save",
    "heads",
    "log",
    "journal",
    "show",
    "graph",
    "diff",
    "size-report",
    "verify",
    "ids",
    "reachability",
];

/// Why macOS refuses a verb, for the verbs whose reason is known; a verb
/// not named here gets the general reason.
const MACOS_REFUSED_WHY: &[(&str, &str)] = &[
    ("load", MACOS_WRITES_TREES),
    ("take", MACOS_WRITES_TREES),
    ("restore", MACOS_WRITES_TREES),
    ("restore-files", MACOS_WRITES_TREES),
    ("materialize", MACOS_WRITES_TREES),
    (
        "prove",
        "it restores the checkpoint into scratch and judges the result, and restoring on \
         APFS waits on one Unicode-normalization and case policy",
    ),
    (
        "ws",
        "workspace verbs create, replace and delete directory trees, and those safety \
         checks are proven on Linux only",
    ),
    ("fork", MACOS_CHANGES_STORE),
    ("delete", MACOS_CHANGES_STORE),
    ("overwrite", MACOS_CHANGES_STORE),
    ("undo", MACOS_CHANGES_STORE),
    ("redo", MACOS_CHANGES_STORE),
    ("gc", MACOS_CHANGES_STORE),
    ("upgrade", MACOS_CHANGES_STORE),
];

const MACOS_WRITES_TREES: &str = "writing a checkpoint back into a directory on APFS waits on \
     one Unicode-normalization and case policy and on directory durability for deletions";

const MACOS_CHANGES_STORE: &str =
    "changing heads, the journal or the store's objects on macOS is not reviewed yet";

const MACOS_GENERAL_WHY: &str = "it is not reviewed for macOS yet";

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

/// `Err` when `parsed` is a verb this platform does not run.
pub(crate) fn refuse_unsupported_verbs(parsed: &ParsedArgs) -> Result<(), CheckpointError> {
    refuse_unsupported_verbs_on(Platform::CURRENT, parsed)
}

/// The decision with the platform as an argument, so Linux can test the
/// Windows and macOS answers too.
pub(crate) fn refuse_unsupported_verbs_on(
    platform: Platform,
    parsed: &ParsedArgs,
) -> Result<(), CheckpointError> {
    match platform {
        Platform::Windows => refuse_on_windows(parsed),
        Platform::MacOs => refuse_on_macos(parsed),
        Platform::Other => Ok(()),
    }
}

/// macOS: an allow list of whole verbs.
fn refuse_on_macos(parsed: &ParsedArgs) -> Result<(), CheckpointError> {
    let verb = parsed.command.as_str();
    if MACOS_VERBS.contains(&verb) {
        return Ok(());
    }
    let why = MACOS_REFUSED_WHY
        .iter()
        .find(|(name, _)| *name == verb)
        .map_or(MACOS_GENERAL_WHY, |(_, why)| *why);
    let sub = (verb == "ws")
        .then(|| parsed.positional.first().map(String::as_str))
        .flatten();
    let what = match sub {
        Some(sub) => format!("`ckpt ws {sub}`"),
        None => format!("`ckpt {verb}`"),
    };
    Err(refusal(
        UNSUPPORTED_ON_MACOS,
        format!("{what} is not supported on macOS yet: {why}. Nothing was changed."),
        JsonObject::from([
            ("verb", JsonValue::from(verb)),
            ("subcommand", sub.map_or(JsonValue::Null, JsonValue::from)),
            ("flag", JsonValue::Null),
            ("platform", JsonValue::from("macos")),
            (
                "hint",
                JsonValue::from(
                    "on macOS, `ckpt init`, `ckpt save` and the verbs that only read (heads, \
                     log, journal, show, graph, diff, size-report, verify, ids, reachability) \
                     run; restore a checkpoint on Linux for now",
                ),
            ),
        ]),
    ))
}

/// Windows: the workspace verbs that delete or replace trees.
fn refuse_on_windows(parsed: &ParsedArgs) -> Result<(), CheckpointError> {
    if parsed.command != "ws" {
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
            let error = refuse_unsupported_verbs_on(Platform::Windows, &parsed(words)).unwrap_err();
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
            let error = refuse_unsupported_verbs_on(
                Platform::Windows,
                &parse_args(&words).expect("parses"),
            )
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
            assert!(refuse_unsupported_verbs_on(Platform::Windows, &inline).is_err());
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
                refuse_unsupported_verbs_on(Platform::Windows, &parsed(words)).is_ok(),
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
            assert!(refuse_unsupported_verbs_on(Platform::Windows, &parsed(words)).is_ok());
        }
        for words in [
            &["ws", "reclaim", "x"][..],
            &["ws", "new", "a", "--recycle"],
            &["ws", "new", "a", "--continue"],
            &["ws", "new", "a", "--sync"],
            &["ws", "adopt", "d"],
        ] {
            assert!(refuse_unsupported_verbs_on(Platform::Other, &parsed(words)).is_ok());
        }
    }

    #[test]
    fn macos_runs_init_save_and_the_verbs_that_only_read() {
        for words in [
            &["init"][..],
            &["init", "--project", "webapp"],
            &["save"],
            &["save", "-m", "note", "--allow-unchanged"],
            &["heads"],
            &["log"],
            &["journal"],
            &["show"],
            &["graph"],
            &["diff"],
            &["size-report"],
            &["verify", "--quick"],
            &["ids"],
            &["reachability"],
        ] {
            assert!(
                refuse_unsupported_verbs_on(Platform::MacOs, &parsed(words)).is_ok(),
                "{words:?}"
            );
        }
    }

    #[test]
    fn macos_refuses_every_other_verb_with_its_reason() {
        for words in [
            &["load", "main"][..],
            &["take", "main", "--", "a"],
            &["restore", "main"],
            &["restore-files", "main"],
            &["materialize", "main", "--into", "x"],
            &["prove"],
            &["fork", "x"],
            &["delete", "x"],
            &["overwrite", "x"],
            &["undo"],
            &["redo"],
            &["gc"],
            &["upgrade"],
            &["ws"],
            &["ws", "new", "a"],
            &["ws", "list"],
        ] {
            let Ok(parsed) = parse_args(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>())
            else {
                panic!("{words:?} does not parse");
            };
            let error = refuse_unsupported_verbs_on(Platform::MacOs, &parsed).unwrap_err();
            assert_eq!(error.code, UNSUPPORTED_ON_MACOS, "{words:?}");
            assert!(
                error.message.contains("not supported on macOS yet"),
                "{}",
                error.message
            );
            assert!(
                !error.message.contains(MACOS_GENERAL_WHY),
                "{words:?} should name its own reason: {}",
                error.message
            );
            assert_eq!(crate::refusal::exit_code_for(error.code), 1);
        }
        let ws =
            refuse_unsupported_verbs_on(Platform::MacOs, &parsed(&["ws", "new", "a"])).unwrap_err();
        assert!(ws.message.contains("`ckpt ws new`"), "{}", ws.message);
    }

    #[test]
    fn every_verb_is_either_run_or_refused_with_a_reason_on_macos() {
        // A verb added later refuses on macOS by default; this keeps the two
        // tables naming real verbs, each once.
        let mut verbs: Vec<&str> = crate::help::VERBS
            .iter()
            .filter_map(|v| v.name.split(' ').next())
            .collect();
        verbs.dedup();
        for name in MACOS_VERBS
            .iter()
            .chain(MACOS_REFUSED_WHY.iter().map(|(n, _)| n))
        {
            assert!(verbs.contains(name), "{name} is not a verb");
        }
        for name in &verbs {
            let run = MACOS_VERBS.contains(name);
            let refused = MACOS_REFUSED_WHY.iter().any(|(n, _)| n == name);
            assert!(run != refused, "{name}: run {run}, refused {refused}");
        }
    }

    #[test]
    fn windows_and_other_platforms_ignore_the_macos_list() {
        for words in [&["load", "main"][..], &["gc"], &["undo"], &["prove"]] {
            assert!(refuse_unsupported_verbs_on(Platform::Windows, &parsed(words)).is_ok());
            assert!(refuse_unsupported_verbs_on(Platform::Other, &parsed(words)).is_ok());
        }
    }
}
