//! Run a command in a workspace's systemd user scope.

use std::path::Path;
use std::time::Duration;

use checkpoint_format::error::refusal;
use checkpoint_format::JsonObject;
use checkpoint_workspace::registry::{liveness, Registry, REGISTRY_DIR, STATE_READY};
use checkpoint_workspace::session::{self, ScopeState};

use crate::args::ParsedArgs;
use crate::store::{resolve_store, CliError};

use super::usage;

/// Start `command` in the workspace's tree inside a systemd user scope of
/// its own (docs/HAZARDS.md, Agent sessions). The command owns stdin,
/// stdout and stderr; ckpt's own lines go to stderr. Exits with the
/// command's exit code (1 when it was killed by a signal).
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
    session::user_systemd().map_err(|why| {
        refusal(
            "ws/run-unsupported",
            format!("ws run needs a user systemd to keep the session's processes together: {why}"),
            JsonObject::new(),
        )
    })?;
    // The command's arguments, the start marker's path included, must reach
    // it as given: a systemd-run that expands `$NAME` is told not to.
    let verbatim = session::systemd_run_verbatim_args().map_err(|why| {
        refusal(
            "ws/run-unsupported",
            format!("whether systemd-run passes the command's arguments on as given cannot be told: {why}"),
            JsonObject::new(),
        )
    })?;
    // An earlier session must be shown to have ended before a new one.
    let ended = match &record.session {
        None => None,
        Some(earlier) => match session::session_state(earlier) {
            ScopeState::Ended => Some(earlier.unit.clone()),
            ScopeState::Running { .. } => {
                return Err(refusal(
                    "ws/session-active",
                    format!(
                        "{} already has a session running ({}); one at a time",
                        record.name, earlier.unit
                    ),
                    JsonObject::new(),
                )
                .into())
            }
            ScopeState::CannotTell(why) => {
                return Err(refusal(
                    "ws/cannot-tell",
                    format!(
                        "whether {}'s earlier session ended cannot be told: {why}",
                        record.name
                    ),
                    JsonObject::new(),
                )
                .into())
            }
        },
    };
    let unit = session::new_unit(&record.workspace_id)?;
    let runner = session::own_identity().ok_or_else(|| {
        refusal(
            "ws/run-unsupported",
            "ws run could not identify its process in /proc",
            JsonObject::new(),
        )
    })?;
    let released_before = record.released_at.clone();
    // The runner keeps the session live before systemd has created the scope.
    registry.begin_session(
        &record.workspace_id,
        &unit,
        Some(runner.clone()),
        ended.as_deref(),
    )?;
    // Proof that the scope ran the command: written inside the scope, just
    // before the command is exec'd, only once it is found (finding 3).
    let started = opened
        .root
        .join(REGISTRY_DIR)
        .join(format!(".{unit}.started"));
    // waits: no, `ws run` is refused on Windows.
    let _ = std::fs::remove_file(&started);
    sweep_start_markers(&opened.root);
    // Probe and launch systemd-run from the same directory, so relative
    // PATH entries resolve the same way. The wrapper enters the workspace.
    let child = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .args(&verbatim)
        .arg(format!("--unit={unit}"))
        .args(["--", "/bin/sh", "-c", START_WRAPPER])
        .arg(&started)
        .arg(&runner)
        .arg(&record.path)
        .args(&parsed.rest)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(err) => {
            registry.abandon_session(&record.workspace_id, &unit, released_before)?;
            return Err(run_failed(format!(
                "systemd-run could not be started: {err}"
            )));
        }
    };
    // The marker is looked for WHILE the command runs and removed the moment
    // it is seen, so only a marker whose ckpt died ever grows old enough to
    // be swept (PR #37 re-review: a swept live marker read as "never
    // started").
    let mut began = false;
    let status = loop {
        if !began && std::fs::symlink_metadata(&started).is_ok() {
            began = true;
            // waits: no, `ws run` is refused on Windows.
            let _ = std::fs::remove_file(&started);
        }
        if let Some(status) = child.try_wait().map_err(|err| {
            run_failed(format!(
                "waiting for systemd-run failed ({err}); the session in {unit} is still recorded"
            ))
        })? {
            if !began && std::fs::symlink_metadata(&started).is_ok() {
                began = true;
                // waits: no, `ws run` is refused on Windows.
                let _ = std::fs::remove_file(&started);
            }
            break status;
        }
        std::thread::sleep(Duration::from_millis(if began { 200 } else { 20 }));
    };
    // Only an ended scope can be released or have its previous release restored.
    let scope_after = session::settled_scope_state(&unit);
    if !began {
        let outcome = if scope_after == ScopeState::Ended {
            registry.abandon_session(&record.workspace_id, &unit, released_before)?;
            "the previous release state was restored".to_string()
        } else {
            format!("the session in {unit} is still recorded")
        };
        return match status.code() {
            Some(code @ (126 | 127)) => {
                crate::emit::diagnostic(format_args!(
                    "ckpt: {}: the command did not start; {outcome}",
                    record.name
                ));
                Ok(code)
            }
            _ => Err(run_failed(format!(
                "systemd-run returned {status} before the command started; {outcome}"
            ))),
        };
    }
    match scope_after {
        ScopeState::Ended => {
            if registry.end_session(&record.workspace_id, &unit)? {
                crate::emit::diagnostic(format_args!("ckpt: {} released: its session ended", record.name));
            }
        }
        ScopeState::Running { processes } => crate::emit::diagnostic(format_args!(
            "ckpt: {}'s session goes on: {processes} process(es) still in {unit}; it is released when they end",
            record.name
        )),
        ScopeState::CannotTell(why) => crate::emit::diagnostic(format_args!(
            "ckpt: whether {}'s session ended cannot be told ({why}); a later stale reclaim looks again",
            record.name
        )),
    }
    Ok(status.code().unwrap_or(1))
}

fn run_failed(message: String) -> CliError {
    refusal("ws/run-failed", message, JsonObject::new()).into()
}

/// `/bin/sh -c <script> <marker> <runner identity> <workspace> <command...>`.
/// The runner must still be alive once the scope exists. If it died before
/// scope creation, another ckpt may have already observed that unit absent.
/// Read the same PID and start time used by session_state, then resolve only
/// executable files (command -v would also return shell builtins and strip
/// trailing newlines in command substitution). Write the marker just before
/// exec, after rejecting the launch failures we can detect in advance.
const START_WRAPPER: &str = r##"
fail() { printf 'ckpt ws run: %s\n' "$2" >&2; exit "$1"; }
runner_alive() (
  IFS=' ' read -r stat < "/proc/${1%:*}/stat" || return 1
  set -f
  set -- "${1#*:}" ${stat##*) }
  [ "$1" = "${21}" ]
)
runner_alive "$1" 2>/dev/null || fail 1 'the ckpt runner ended before the command could start'
cd "$2" || fail 1 'could not enter the workspace'
shift 2

find_executable() {
  case $1 in
    '') return 127 ;;
    */*)
      [ -e "$1" ] || return 127
      [ -f "$1" ] && [ -x "$1" ] || return 126
      executable=$1
      ;;
    *)
      search=$PATH
      failure=127
      while :; do
        directory=${search%%:*}
        executable=${directory:-.}/$1
        if [ -f "$executable" ] && [ -x "$executable" ]; then break; fi
        if [ -e "$executable" ]; then failure=126; fi
        case $search in
          *:*) search=${search#*:} ;;
          *) return "$failure" ;;
        esac
      done
      ;;
  esac
  case $executable in
    /*|./*|../*) ;;
    *) executable=./$executable ;;
  esac
}
find_executable "$1"
case $? in
  126) fail 126 "$1: not an executable file" ;;
  127) fail 127 "$1: command not found" ;;
esac
if [ "$(dd if="$executable" bs=2 count=1 2>/dev/null)" = "#!" ]; then
  interpreter=$(sed -n '1{s/^#![[:blank:]]*\([^[:blank:]]*\).*/\1/p;q;}' "$executable")
  [ -f "$interpreter" ] && [ -x "$interpreter" ] ||
    fail 126 "$1: its interpreter $interpreter cannot be run"
fi
# Shells that parse exec options need an explicit argv[0] for a name
# beginning with -. Disable PATH lookup so the probe cannot run a file named -a.
if [ "${1#-}" != "$1" ] &&
   (PATH=/dev/null exec -a sh /bin/sh -c '[ "$0" = sh ]') 2>/dev/null; then
  name=$1
  shift
  : > "$0" && exec -a "$name" "$executable" "$@"
else
  : > "$0" && exec "$@"
fi"##;

/// Start markers left by a `ws run` that was killed are older than any
/// start-up: remove those over an hour old (clutter; the registry ignores
/// them).
fn sweep_start_markers(store: &Path) {
    let dir = store.join(REGISTRY_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !(name.starts_with(".ckpt-ws-") && name.ends_with(".scope.started")) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(60 * 60));
        if old {
            // waits: no, `ws run` is refused on Windows.
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
