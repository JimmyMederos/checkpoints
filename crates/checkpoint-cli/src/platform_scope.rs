//! What this build refuses because the platform's safety case is not made yet.
//!
//! Workspace verbs that free or replace directory trees lean on safeguards
//! that were first proven on Linux only: mount and bind-mount detection,
//! delete-through-handles with no cross-mount guarantee, the
//! rename-into-trash and resume protocol, git state checks, the holder scan.
//! On Windows each verb runs once its own were reviewed against junctions,
//! sharing violations, case and 8.3 aliases and reserved names. The rest
//! refuse there before they open a store, take a lock or read the tree.
//! Nothing is changed.
//!
//! What runs on Windows:
//!
//! - the set that deletes nothing but what ckpt made itself: `ws new`, with
//!   `--continue` and `--abandon` (they remove the private staging of a tree
//!   that was never placed, only while its access list is what ckpt gave it and
//!   nobody else's work is in it) and `--sync`; `ws list`, `ws status`, `ws path`, `ws release` (a
//!   registry flag) and `ws verify` (it reads the tree and syncs files; it
//!   never changes one);
//! - `ws reclaim`: the one that deletes a tree, after it is saved
//!   (docs/HAZARDS.md W12): of one workspace you name, with `--stale` of those
//!   that are idle and in no use (W43), and `--move-back`, which returns one
//!   that `--stale` took. Every flag it has on Linux is taken; `--sudo-scan`
//!   does nothing.
//!
//! - `ws adopt`, which registers a folder that a reclaim may delete later: it
//!   refuses one that a reclaim must not touch or could not remove (W47), and
//!   changes nothing but its marker, its record and Git's exclude file;
//! - `ws forget`, which removes a record of this store, and only of a workspace
//!   that is another project's (H199);
//! - `ws save`, which reads the tree and writes the workspace's own head;
//! - `ws restore`, which brings a reclaimed workspace back (W51): it makes a
//!   tree where nothing is, finishes or lets go of a restore that stopped, and
//!   removes no folder but the private one it made itself.
//!
//! Everything else is refused, so a verb or a flag of `ws reclaim`, `ws adopt`,
//! `ws save` or `ws restore` added later is refused on Windows until it is listed here. So
//! are the `ws new` flags that recycle a tree.
//!
//! On macOS the descriptor backend is new, and the gate allows
//! `init`, `save`, `load`, `restore-files`, the history verbs (`undo`, `redo`,
//! `fork`, `delete`, `overwrite`), `gc` and the verbs that
//! only read the store or the tree (`heads`, `log`, `journal`, `show`,
//! `graph`, `diff`, `size-report`, `verify`, `ids`, `reachability`). `load`
//! and `restore-files` require an APFS destination and admit previews and
//! recovery. Store writes require APFS, and GC previews can read other volumes.
//! Workspaces admit `list`, `status`, `path`, `release` and `forget`, plus fresh
//! unsynced `new` and `verify` on APFS. Every other verb or workspace mode
//! refuses until its macOS review lands.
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

/// The verbs macOS runs.
const MACOS_VERBS: &[&str] = &[
    "init",
    "save",
    "load",
    "restore-files",
    "undo",
    "redo",
    "fork",
    "delete",
    "overwrite",
    "gc",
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
    ("take", MACOS_WRITES_TREES),
    (
        "restore",
        "restoring environment state has not been reviewed for macOS",
    ),
    ("materialize", MACOS_WRITES_TREES),
    (
        "prove",
        "restoring the checkpoint into scratch to judge the result has not been reviewed for macOS",
    ),
    (
        "ws",
        "this workspace subcommand has not been reviewed for macOS",
    ),
    (
        "upgrade",
        "store-wide migration has not been reviewed for macOS",
    ),
];

const MACOS_WRITES_TREES: &str =
    "its file selection or publication path has not been reviewed for macOS";

const MACOS_GENERAL_WHY: &str = "it is not reviewed for macOS yet";

/// The macOS workspace subcommands and the extra flags each admits.
const MACOS_WS_MODES: &[(&str, &[&str])] = &[
    ("list", &["status", "all"]),
    ("status", &[]),
    ("path", &[]),
    ("release", &["undo"]),
    ("forget", &["all-foreign", "dry-run", "yes"]),
    (
        "new",
        &["rev", "branch", "detach", "path", "threads", "dry-run"],
    ),
    ("verify", &[]),
];

/// The `ws` subcommands Windows runs.
const WINDOWS_WS_SUBCOMMANDS: &[&str] = &[
    "new", "list", "status", "path", "release", "verify", "reclaim", "adopt", "save", "restore",
    "forget",
];

/// The flags Windows runs, besides the common ones, of the subcommands that
/// choose, register, save or delete a tree: an allow list, because what is not
/// on it may do that in another way.
const WINDOWS_FLAGS: &[(&str, &[&str])] = &[
    (
        "new",
        &[
            "rev", "branch", "detach", "path", "sync", "no-sync", "threads", "dry-run", "continue",
            "abandon",
        ],
    ),
    (
        "reclaim",
        &[
            "dry-run",
            "yes",
            "keep-branch",
            "stale",
            "idle",
            "grace",
            "released-only",
            "sudo-scan",
            "purge-only",
            "move-back",
        ],
    ),
    ("adopt", &["name"]),
    ("forget", &["all-foreign", "dry-run", "yes"]),
    ("save", &[]),
    (
        "restore",
        &["to", "name", "files-only", "dry-run", "yes", "abandon"],
    ),
];

/// Why Windows refuses the `ws new` flags that are known not to run there.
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

/// macOS: an allow list of verbs and workspace modes.
fn refuse_on_macos(parsed: &ParsedArgs) -> Result<(), CheckpointError> {
    let verb = parsed.command.as_str();
    if MACOS_VERBS.contains(&verb) {
        return Ok(());
    }
    let mut why = MACOS_REFUSED_WHY
        .iter()
        .find(|(name, _)| *name == verb)
        .map_or(MACOS_GENERAL_WHY, |(_, why)| *why);
    let sub = (verb == "ws")
        .then(|| parsed.positional.first().map(String::as_str))
        .flatten();
    let flag = if let Some((_, modes)) = MACOS_WS_MODES.iter().find(|(name, _)| Some(*name) == sub)
    {
        let Some((flag, _)) = parsed.flags.iter().find(|(flag, _)| {
            let flag = flag.as_str();
            !crate::help::COMMON_FLAGS.contains(&flag) && flag != "help" && !modes.contains(&flag)
        }) else {
            return Ok(());
        };
        why = "this workspace mode has not been reviewed for macOS";
        Some(flag.as_str())
    } else {
        None
    };
    let what = match (sub, flag) {
        (Some(sub), Some(flag)) => format!("`ckpt ws {sub} --{flag}`"),
        (Some(sub), None) => format!("`ckpt ws {sub}`"),
        (None, _) => format!("`ckpt {verb}`"),
    };
    Err(refusal(
        UNSUPPORTED_ON_MACOS,
        format!("{what} is not supported on macOS yet: {why}. Nothing was changed."),
        JsonObject::from([
            ("verb", JsonValue::from(verb)),
            ("subcommand", sub.map_or(JsonValue::Null, JsonValue::from)),
            ("flag", flag.map_or(JsonValue::Null, JsonValue::from)),
            ("platform", JsonValue::from("macos")),
            (
                "hint",
                JsonValue::from(
                    "on macOS, `ckpt init`, `ckpt save`, `ckpt load`, `ckpt restore-files`, \
                     `ckpt undo`, `ckpt redo`, `ckpt fork`, `ckpt delete`, `ckpt overwrite`, `ckpt gc` and \
                     the verbs that only read (heads, log, journal, show, graph, diff, \
                     size-report, verify, ids, reachability) run. Workspace support includes \
                     status, list with optional --status and --all, path, release with optional --undo, forget, \
                     fresh unsynced new and verify. Store writes, restore destinations, and \
                     workspace creation and verification require APFS",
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
        Some(sub) => {
            let runs = WINDOWS_FLAGS.iter().find(|(name, _)| *name == sub);
            let refused = runs.and_then(|(_, runs)| {
                let mut flags = parsed.flags.iter().map(|(flag, _)| flag.as_str());
                flags.find(|flag| {
                    !crate::help::COMMON_FLAGS.contains(flag)
                        && *flag != "help"
                        && !runs.contains(flag)
                })
            });
            match refused {
                Some(flag) => (
                    format!("`ckpt ws {sub} --{flag}`"),
                    WINDOWS_REFUSED_NEW_FLAGS
                        .iter()
                        .find(|(name, _)| sub == "new" && *name == flag)
                        .map_or("this flag of it was not reviewed there", |(_, why)| *why),
                    Some(flag),
                ),
                None => return Ok(()),
            }
        }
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
                    "on Windows, `ckpt ws new` (without --recycle), `adopt`, `list`, `status`, `path`, `save`, `release`, `forget`, \
                     `verify`, `reclaim` (of one workspace, or --stale, and --move-back) and `restore` run; \
                     run the other workspace verbs on Linux",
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
            &["ws", "setup-holder-scan"],
            &["ws", "run", "name", "--", "true"],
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

    /// Every flag of these, each alone: exactly the listed ones and the
    /// common ones run on Windows, also one added later.
    #[test]
    fn every_flag_of_the_listed_verbs_runs_on_windows_and_no_other() {
        for (sub, runs) in WINDOWS_FLAGS {
            let verb = format!("ws {sub}");
            let spec = crate::help::VERBS.iter().find(|v| v.name == verb).unwrap();
            let mut known = 0;
            for (left, _) in spec.flags {
                let (name, value) = left.split_once(' ').unwrap_or((left, ""));
                let name = name.trim_start_matches('-');
                known += usize::from(runs.contains(&name));
                let mut words = vec!["ws".to_string(), sub.to_string(), "a".into()];
                words.push(format!("--{name}"));
                if !value.is_empty() {
                    words.push("1h".into());
                }
                let answer =
                    refuse_unsupported_verbs_on(Platform::Windows, &parse_args(&words).unwrap());
                let refused = WINDOWS_REFUSED_NEW_FLAGS.iter().any(|(no, _)| *no == name);
                assert_eq!(answer.is_err(), *sub == "new" && refused, "{sub} {name}");
            }
            assert_eq!(known, runs.len(), "{sub}: a listed flag it does not have");
            // One of another verb, as one added later would be.
            let mut words = parsed(&["ws", sub, "a"]);
            words
                .flags
                .push(("recycle".into(), crate::args::FlagValue::Bare));
            let error = refuse_unsupported_verbs_on(Platform::Windows, &words).unwrap_err();
            assert_eq!(error.code, UNSUPPORTED_ON_PLATFORM);
            let said = format!("`ckpt ws {sub} --recycle`");
            assert!(error.message.contains(&said), "{}", error.message);
            let flag = error.detail.get("flag").and_then(JsonValue::as_str);
            assert_eq!(flag, Some("recycle"));
        }
    }

    #[test]
    fn the_listed_verbs_run_on_windows() {
        for words in [
            &["ws", "reclaim", "agent-1"][..],
            &["ws", "reclaim", "agent-1", "--dry-run", "--json"],
            &["ws", "reclaim", "agent-1", "--yes", "--keep-branch"],
            &["ws", "reclaim", "agent-1", "--yes", "--store", "s"],
            &["ws", "reclaim", "agent-1", "--move-back"],
            &["ws", "reclaim", "--stale", "--dry-run", "--json"],
            &[
                "ws",
                "reclaim",
                "--stale",
                "--yes",
                "--idle",
                "7d",
                "--grace=1d",
            ],
            &[
                "ws",
                "reclaim",
                "--stale",
                "--yes",
                "--released-only",
                "--purge-only",
            ],
            &["ws", "reclaim", "--stale", "--yes", "--sudo-scan"],
            &["ws", "adopt", "some-dir"],
            &["ws", "adopt", "some-dir", "--name", "agent-1", "--json"],
            &["ws", "adopt", "some-dir", "--store", "s"],
            &["ws", "save", "agent-1"],
            &["ws", "save", "agent-1", "--store=s", "--json"],
            &["ws", "restore", "agent-1", "--dry-run", "--json"],
            &[
                "ws",
                "restore",
                "agent-1",
                "--yes",
                "--to",
                "d",
                "--name",
                "b",
                "--files-only",
            ],
            &["ws", "restore", "agent-1", "--abandon", "--store=s"],
            &["ws", "new", "agent-1"],
            &["ws", "new", "agent-1", "--rev", "HEAD~1", "--detach"],
            &["ws", "new", "agent-1", "--branch", "b", "--path", "p"],
            &["ws", "new", "agent-1", "--dry-run", "--json"],
            &["ws", "new", "agent-1", "--threads", "4"],
            &["ws", "new", "agent-1", "--sync"],
            &["ws", "new", "agent-1", "--continue"],
            &["ws", "new", "agent-1", "--abandon"],
            &["ws", "list"],
            &["ws", "list", "--json"],
            &["ws", "status"],
            &["ws", "status", "some-dir"],
            &["ws", "path", "agent-1"],
            &["ws", "release", "agent-1"],
            &["ws", "release", "agent-1", "--undo"],
            &["ws", "forget", "agent-1", "--yes"],
            &["ws", "forget", "--all-foreign", "--dry-run"],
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
    fn macos_runs_store_save_restore_history_collection_and_reading_verbs() {
        for words in [
            &["init"][..],
            &["init", "--project", "webapp"],
            &["save"],
            &["save", "-m", "note", "--allow-unchanged"],
            &["load", "main", "--yes"],
            &["load", "main", "--dry-run"],
            &["restore-files", "main", "--yes"],
            &["restore-files", "main", "--dry-run"],
            &["undo", "--escalate"],
            &["redo"],
            &["fork", "main", "side", "--load", "--yes"],
            &["delete", "side", "--force"],
            &["overwrite", "side", "main", "--yes"],
            &["gc"],
            &["gc", "--dry-run"],
            &[
                "gc",
                "--yes",
                "--store",
                "store",
                "--project",
                "webapp",
                "--json",
            ],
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
            &["take", "main", "--", "a"][..],
            &["take", "--continue", "--yes"],
            &["take", "--abort", "--dry-run"],
            &["restore", "main"],
            &["materialize", "main", "--into", "x"],
            &["prove"],
            &["upgrade"],
            &["ws"],
            &["ws", "setup-holder-scan"],
            &["ws", "new", "a", "--sync"],
            &["ws", "new", "a", "--continue"],
            &["ws", "new", "a", "--abandon"],
            &["ws", "new", "a", "--recycle"],
            &["ws", "new", "a", "--recycle-from", "other"],
            &["ws", "new", "a", "--sudo-scan"],
            &["ws", "new", "a", "--no-fallback"],
            &["ws", "new", "a", "--no-sync"],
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
        let ws = refuse_on_macos(&parsed(&["ws", "new", "a", "--continue"])).unwrap_err();
        assert_eq!(ws.detail.get("flag"), Some(&JsonValue::from("continue")));
    }

    #[test]
    fn macos_workspace_modes_allow_observation_registry_fresh_new_and_verify() {
        for words in [
            &["ws", "list"][..],
            &["ws", "list", "--store=store", "--json"],
            &["ws", "list", "--status", "--json"],
            &["ws", "list", "--all"],
            &["ws", "list", "--all", "--status", "--json"],
            &["ws", "status"],
            &["ws", "status", "tree", "--store=store"],
            &["ws", "path", "agent"],
            &["ws", "release", "agent"],
            &["ws", "release", "agent", "--undo"],
            &["ws", "forget", "agent", "--yes"],
            &["ws", "forget", "--all-foreign", "--dry-run"],
            &["ws", "new", "agent"],
            &["ws", "new", "agent", "--rev", "HEAD~1", "--detach"],
            &[
                "ws",
                "new",
                "agent",
                "--branch",
                "agent-branch",
                "--path",
                "tree",
            ],
            &[
                "ws",
                "new",
                "agent",
                "--threads",
                "4",
                "--dry-run",
                "--json",
            ],
            &["ws", "verify", "agent", "--json"],
        ] {
            assert!(refuse_on_macos(&parsed(words)).is_ok(), "{words:?}");
        }
        let error = refuse_on_macos(&parsed(&["ws", "list", "--stale"])).unwrap_err();
        assert_eq!(error.code, UNSUPPORTED_ON_MACOS);
        assert_eq!(error.detail.get("flag"), Some(&JsonValue::from("stale")));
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
            let runs = MACOS_VERBS.iter().filter(|n| *n == name).count();
            let refusals = MACOS_REFUSED_WHY.iter().filter(|(n, _)| n == name).count();
            assert_eq!(runs + refusals, 1, "{name}: run {runs}, refused {refusals}");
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
