//! `ckpt ws run`: a command in a workspace, in a session the operating
//! system keeps (Linux: a systemd user scope, `run/systemd.rs`; Windows: a
//! job object, `run/windows.rs`).

use checkpoint_format::error::refusal;
use checkpoint_format::JsonObject;
use checkpoint_workspace::registry::{liveness, Record, Registry, SessionEnd, STATE_READY};
use checkpoint_workspace::session::{self, ScopeState};

use crate::args::ParsedArgs;
use crate::store::{resolve_store, CliError};

use super::usage;

#[cfg(not(windows))]
mod systemd;
#[cfg(windows)]
mod windows;

/// Start `command` in the workspace's tree in a session of its own
/// (docs/HAZARDS.md, Agent sessions). The command owns stdin, stdout and
/// stderr; ckpt's own lines go to stderr. Exits with the command's exit code
/// (1 when it was killed by a signal, on Linux).
pub(crate) fn cmd_ws_run(parsed: &ParsedArgs) -> Result<i32, CliError> {
    let selector = match parsed.positional.len() {
        2 => parsed.positional[1].as_str(),
        n if n < 2 => {
            return Err(usage(
                "ws run takes the workspace and then, after --, the command to run in it",
                String::new(),
            ))
        }
        _ => {
            return Err(usage(
                "ws run takes one workspace; put the command after --",
                parsed.positional[2..].join(" "),
            ))
        }
    };
    if parsed.rest.is_empty() {
        return Err(usage(
            "ws run needs the command to run after -- (for example: ckpt ws run agent-2 -- codex)",
            String::new(),
        ));
    }
    let wait = parsed.flag_bool("wait");
    if wait && !cfg!(windows) {
        return Err(usage(
            "ws run --wait is for Windows, where what the command leaves running is ended when \
             it returns; here the session lasts while any process of its scope runs, without \
             ckpt waiting",
            "--wait".to_string(),
        ));
    }
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let record = registry.resolve(selector)?;
    registry.refuse_anothers(&record)?;
    // The tree must still be this workspace's (PR #37 review, finding 6).
    // (A workspace that is not ready is refused below, naming its way out.)
    if record.state == STATE_READY && !liveness(&record).is_ok() {
        return Err(refusal(
            "ws/marker-mismatch",
            format!(
                "{} is not the tree registered as {} (missing, moved or its marker does not agree); see `ckpt ws list`",
                record.path, record.name
            ),
            JsonObject::new(),
        )
        .into());
    }
    #[cfg(windows)]
    {
        windows::run(parsed, &opened.root, &registry, &record, wait)
    }
    #[cfg(not(windows))]
    {
        systemd::run(parsed, &opened.root, &registry, &record)
    }
}

/// An earlier session must be shown to have ended before a new one: the
/// unit of the ended one, to clear, or `None` when there is none.
fn earlier_session_ended(record: &Record) -> Result<Option<String>, CliError> {
    match &record.session {
        None => Ok(None),
        Some(earlier) => match session::session_state(earlier) {
            ScopeState::Ended => Ok(Some(earlier.unit.clone())),
            ScopeState::Running { .. } => Err(refusal(
                "ws/session-active",
                format!(
                    "{} already has a session running ({}); one at a time",
                    record.name, earlier.unit
                ),
                JsonObject::new(),
            )
            .into()),
            ScopeState::CannotTell(why) => Err(refusal(
                "ws/cannot-tell",
                format!(
                    "whether {}'s earlier session ended cannot be told: {why}",
                    record.name
                ),
                JsonObject::new(),
            )
            .into()),
        },
    }
}

/// The line for a session recorded as ended: released, or kept (`ws release
/// --undo` while it ran).
fn said_ended(name: &str, ended: SessionEnd) {
    match ended {
        SessionEnd::Released => {
            crate::emit::diagnostic(format_args!("ckpt: {name} released: its session ended"));
        }
        SessionEnd::Kept => crate::emit::diagnostic(format_args!(
            "ckpt: {name}'s session ended; it is kept (not released), as `ws release --undo` said"
        )),
        SessionEnd::NotRecorded => {}
    }
}

fn run_failed(message: String) -> CliError {
    refusal("ws/run-failed", message, JsonObject::new()).into()
}
