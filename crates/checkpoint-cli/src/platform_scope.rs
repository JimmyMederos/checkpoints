//! What this build refuses because the platform's safety case is not made yet.
//!
//! Workspace verbs (`ckpt ws ...`) free whole directory trees. Their
//! safeguards (mount and bind-mount detection, delete-through-handles with no
//! cross-mount guarantee, the rename-into-trash and resume protocol, git state
//! checks) are proven on Linux only. On Windows they have not been reviewed
//! against junctions, sharing violations, case and 8.3 aliases or reserved
//! names, so none of them runs there: every `ws` subcommand refuses before it
//! opens a store, takes a lock or reads the tree. Nothing is changed.
//!
//! The refusal is decided from the command line alone, ahead of store
//! discovery, so it cannot be skipped by a flag, a store that has workspaces in
//! it, or a tree that carries a workspace marker.

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::args::ParsedArgs;

/// The refusal code for a verb this platform does not run yet. Exit 1, like
/// any refusal that is neither a usage error nor a cannot-tell.
pub const UNSUPPORTED_ON_PLATFORM: &str = "cli/unsupported-on-windows";

/// `Err` when `parsed` is a workspace verb and the platform is Windows.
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
    let what = match sub {
        Some(sub) => format!("`ckpt ws {sub}`"),
        None => "`ckpt ws`".to_string(),
    };
    Err(refusal(
        UNSUPPORTED_ON_PLATFORM,
        format!(
            "{what} is not supported on Windows yet: workspace verbs delete whole directory \
             trees and their safety checks are proven on Linux only. Nothing was changed."
        ),
        JsonObject::from([
            ("verb", JsonValue::from("ws")),
            ("subcommand", sub.map_or(JsonValue::Null, JsonValue::from)),
            ("platform", JsonValue::from("windows")),
            (
                "hint",
                JsonValue::from(
                    "save and restore the project with `ckpt save`, `ckpt load` and \
                     `ckpt restore-files`; run workspace verbs on Linux",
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
    fn every_ws_subcommand_is_refused_on_windows() {
        for words in [
            &["ws"][..],
            &["ws", "status"],
            &["ws", "adopt", "some-dir"],
            &["ws", "new", "agent-1"],
            &["ws", "new", "agent-1", "--rev", "HEAD~1", "--detach"],
            &["ws", "new", "agent-2", "--recycle", "--sudo-scan"],
            &["ws", "new", "agent-2", "--recycle-from", "agent-1"],
            &["ws", "new", "agent-2", "--continue"],
            &["ws", "path", "agent-1"],
            &["ws", "list"],
            &["ws", "save", "name"],
            &["ws", "reclaim", "name", "--yes"],
            &["ws", "restore", "name"],
        ] {
            let error = refuse_unsupported_verbs_on(true, &parsed(words)).unwrap_err();
            assert_eq!(error.code, UNSUPPORTED_ON_PLATFORM, "{words:?}");
            assert!(error.message.contains("not supported on Windows yet"));
            assert_eq!(crate::refusal::exit_code_for(error.code), 1);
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
        assert!(refuse_unsupported_verbs_on(false, &parsed(&["ws", "reclaim", "x"])).is_ok());
    }
}
