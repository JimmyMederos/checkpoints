//! `ckpt` — the CLI over the checkpoint nucleus, carrying both the
//! read-only views AND the mutating verbs behind the restore ceremony.
//!
//! Verbs: `heads`, `log`, `journal`, `show`, `graph`, `verify`, `prove`,
//! plus the two diagnostics `ids` and `reachability` (the `records` /
//! `reachability` answer shapes). The mutation surface is deliberately
//! MINIMAL: exactly the
//! restore ceremony plus the head/travel slices (`init`,
//! `save --files`, `restore-files`, `fork`, `delete`, `overwrite`, `undo`,
//! `redo`, `load`, `take`) run through the real store, capture, and materializer
//! crates. The read-only `size-report` uses capture's live-tree accounting and
//! `diff` uses checkpoint-diff's bounded comparison engine, and `gc` completes
//! the command set. `prove` writes
//! only the scratch directory it rehearses into (operator-named via `--into`,
//! or a temporary one it removes).
//!
//! The argument parser, `emit`/`summarizeDetail`/`bytes` and the
//! per-verb text renders follow the original JavaScript CLI's contract. The
//! top-level refusal reporter is separate: see
//! [`refusal`] and `docs/CLI.md` for the exit codes and the `--json` envelope.
//!
//! ## Behavior worth knowing
//!
//! - **Never mints.** Opening a store never creates a missing one as a side
//!   effect: an absent `store.json`
//!   here is the `cli/no-project` refusal (exit 1), never a new store.
//! - **History-view `--limit` is typed.** History commands require a whole
//!   number and refuse invalid input with `cli/usage`. `size-report --limit`
//!   deliberately follows ECMAScript `Number(...)` and array-slice
//!   semantics, including NaN, fractions, radix values and infinities.
//! - **No stack traces.** A non-typed failure (raw I/O) prints its message,
//!   not a stack trace; the exit code is still 1.
//! - **`CHECKPOINT_RS_NOW_MS`** (epoch ms) is a test-only clock override for
//!   the windowed views, compiled only under the off-by-default `test-seams`
//!   feature; it is not compiled into normal/release builds and is not part of
//!   the operator surface.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod action;
pub mod answers;
pub mod args;
#[cfg(target_os = "linux")]
mod cleanup;
mod cleanup_inventory;
mod diff_verb;
mod discover;
pub mod emit;
mod file_verbs;
mod flag_hint;
mod gc_verb;
mod head_verbs;
mod heads_view;
pub mod help;
mod in_workspace;
mod log_view;
mod materialize_verb;
pub mod mutations;
mod platform_scope;
#[cfg(target_os = "linux")]
mod projects;
mod protect_timer;
mod protect_verb;
pub mod refusal;
pub mod render;
mod report_verbs;
mod restore_files_verb;
pub mod store;
mod store_exclude;
mod travel_verbs;
mod upgrade_verb;
mod version;
mod ws_forget_verb;
mod ws_new_route;
mod ws_new_verb;
mod ws_reclaim_lock;
mod ws_reclaim_verbs;
mod ws_registry_verbs;
mod ws_restore_verbs;
mod ws_stale_verbs;
mod ws_sudo_scan;
mod ws_verbs;

use std::io::Write;

use checkpoint_format::canonical::stringify_json;
use checkpoint_format::error::{refusal, ErrorKind};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::graph::DEFAULT_GRAPH_BUDGET_BYTES;
use checkpoint_integrity::prove::{prove_checkpoint, render_prove, NOT_PROVED, PROVE_CANNOT_TELL};
use checkpoint_integrity::verify::{
    render_verify, verify_store, CANNOT_TELL_CODES as IO_CANNOT_TELL_CODES, VERIFY_CANNOT_TELL,
    VERIFY_DAMAGED, VERIFY_UNKNOWN_SCHEMA,
};

use crate::args::ParsedArgs;
use crate::emit::{emit, pretty, Output};
use crate::store::{now_ms, resolve_store, CliError};

/// How long this command waits for a busy store lock: `--lock-timeout`, else
/// `CKPT_LOCK_TIMEOUT`, else [`checkpoint_store::DEFAULT_LOCK_WAIT`]. Whole
/// or fractional seconds; 0 means do not wait.
fn lock_timeout(flags: &ParsedArgs) -> Result<std::time::Duration, CliError> {
    let (source, raw) = match flags.flag("lock-timeout") {
        Some(raw) => ("--lock-timeout", raw.to_string()),
        None => match std::env::var("CKPT_LOCK_TIMEOUT") {
            Ok(raw) if !raw.trim().is_empty() => ("CKPT_LOCK_TIMEOUT", raw),
            _ => return Ok(checkpoint_store::DEFAULT_LOCK_WAIT),
        },
    };
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|secs| *secs >= 0.0)
        .and_then(|secs| std::time::Duration::try_from_secs_f64(secs).ok())
        .ok_or_else(|| {
            refusal(
                "cli/usage",
                format!("{source} takes a number of seconds, 0 or more; got {raw:?}"),
                JsonObject::from([("value", JsonValue::from(raw.as_str()))]),
            )
            .into()
        })
}

/// History-view `--limit`, typed. These commands require a whole number and
/// refuse invalid input; `size-report` has its own ECMAScript Number
/// and slice-semantics adapter.
fn parse_limit(flags: &ParsedArgs) -> Result<Option<i64>, CliError> {
    match flags.flag("limit") {
        None => Ok(None),
        Some(raw) => match raw.parse::<i64>() {
            Ok(limit) => Ok(Some(limit)),
            Err(_) => Err(refusal(
                "cli/usage",
                format!(
                    "--limit takes a whole number; got {}",
                    stringify_json(&JsonValue::from(raw)).unwrap_or_else(|_| raw.to_string())
                ),
                JsonObject::from([("limit", JsonValue::from(raw))]),
            )
            .into()),
        },
    }
}

/// The refusal for a word that is not a command. A word that was one says
/// what became of it.
pub(crate) fn unknown_command(name: &str) -> CliError {
    let mut detail = JsonObject::from([("command", JsonValue::from(name))]);
    let message = if name == "restore" {
        "`ckpt restore` was removed: it re-applied saved environment values, which this version does not read. For files use `ckpt load`, `ckpt take` or `ckpt restore-files`".to_string()
    } else {
        detail.set(
            "hint",
            JsonValue::from("run `ckpt --help` to list the commands"),
        );
        format!("unknown command: {name}")
    };
    refusal("cli/unknown-command", message, detail).into()
}

fn verify_error(error: CliError) -> CliError {
    match error {
        CliError::Checkpoint(mut error) => {
            error.code = match error.code {
                // The system would not let ckpt read the store, which says
                // nothing about its bytes. The errno stays in the detail.
                _ if error.kind == ErrorKind::Io
                    && error
                        .detail
                        .get("code")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|errno| IO_CANNOT_TELL_CODES.contains(&errno)) =>
                {
                    "verify/store-unreadable"
                }
                "store/unknown-schema-major" => "verify/unknown-store-schema",
                "store/config-unreadable" => "verify/damaged-store-config",
                code => code,
            };
            error.into()
        }
        other => other,
    }
}

fn dispatch(argv: &[String], stdout: &mut impl Write, can_prompt: bool) -> Result<i32, CliError> {
    let (parsed, boolean_error) = args::parse_for_dispatch(argv)?;
    // Before the flags: those it took are gone too.
    if parsed.command == "restore" {
        return Err(unknown_command("restore"));
    }
    let help_requested = parsed.command == "help" || parsed.flag_bool("help");
    if help_requested {
        if let Some(error) = boolean_error {
            return Err(error.into());
        }
        // `ckpt help <command>`, or `ckpt <command> --help`.
        let topic: Vec<String> = if parsed.command == "help" {
            parsed.positional.clone()
        } else {
            std::iter::once(parsed.command.clone())
                .chain(parsed.positional.iter().cloned())
                .collect()
        };
        let text = help::help_text(&topic)?;
        if parsed.flag_bool("json") {
            let document = JsonValue::Object(JsonObject::from([("usage", JsonValue::from(text))]));
            writeln!(stdout, "{}", pretty(&document)?).map_err(into_io)?;
        } else {
            writeln!(stdout, "{text}").map_err(into_io)?;
        }
        return Ok(0);
    }
    let known_command = if boolean_error.is_none() {
        args::reject_unknown_flags(&parsed)?;
        help::reject_flags_the_command_does_not_take(&parsed)?
    } else {
        false
    };

    // Registry commands have the same usage errors on every platform. Parse
    // the lock timeout first, as before, then check usage before the mode gate.
    let registry_wait = if parsed.command == "ws"
        && matches!(
            parsed.positional.first().map(String::as_str),
            Some("list" | "path" | "release")
        ) {
        let wait = lock_timeout(&parsed)?;
        ws_registry_verbs::validate_registry_args(&parsed)?;
        Some(wait)
    } else {
        None
    };

    // Verbs outside this platform's scope refuse from the command line
    // alone, before store discovery, a lock, or any look at a tree.
    platform_scope::refuse_unsupported_verbs(&parsed)?;

    if let Some(error) = boolean_error {
        return Err(error.into());
    }

    if parsed.flag_bool("interactive") && !can_prompt {
        return Err(refusal(
            "cli/usage",
            "interactive cleanup needs a terminal on stdin and stdout. Omit -i for --json or redirected output",
            JsonObject::new(),
        ).into());
    }

    #[cfg(target_os = "linux")]
    if !can_prompt && cleanup::agent::needs_prompt(&parsed) {
        return Err(refusal(
            "cli/usage",
            "provide a session ID or set CKPT_AGENT_SESSION",
            JsonObject::new(),
        )
        .into());
    }

    if known_command && parsed.flag_bool("dry-run") && parsed.flag_bool("yes") {
        return Err(refusal(
            "cli/usage",
            "--dry-run and --yes contradict each other: --dry-run changes nothing",
            JsonObject::from([("got", JsonValue::from("--dry-run --yes"))]),
        )
        .into());
    }

    // Every verb that takes the store lock waits for it, this long. The
    // policy is the calling thread's, for the length of the command.
    let wait = match registry_wait {
        Some(wait) => wait,
        None => lock_timeout(&parsed)?,
    };
    let _lock_wait = checkpoint_store::set_lock_wait(Some(wait));

    checkpoint_reconcile::restore_command::with_invocation(
        parsed.flag("store").map(std::ffi::OsStr::new),
        parsed.flag_bool("accept-different-root"),
        parsed.flag("root").is_none(),
        || dispatch_parsed(&parsed, stdout),
    )
}

fn dispatch_parsed(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    match parsed.command.as_str() {
        "init" => mutations::cmd_init(parsed, stdout),
        "save" => mutations::cmd_save(parsed, stdout),
        "fork" => head_verbs::cmd_fork(parsed, stdout),
        "delete" => head_verbs::cmd_delete(parsed, stdout),
        "overwrite" => head_verbs::cmd_overwrite(parsed, stdout),
        "undo" => travel_verbs::cmd_undo(parsed, stdout),
        "redo" => travel_verbs::cmd_redo(parsed, stdout),
        "load" => file_verbs::cmd_load(parsed, stdout),
        "take" => file_verbs::cmd_take(parsed, stdout),
        "size-report" => report_verbs::cmd_size_report(parsed, stdout),
        "diff" => diff_verb::cmd_diff(parsed, stdout),
        "gc" => gc_verb::cmd_gc(parsed, stdout),
        "upgrade" => upgrade_verb::cmd_upgrade(parsed, stdout),
        "ws" => ws_verbs::cmd_ws(parsed, stdout),
        #[cfg(target_os = "linux")]
        "action" => action::run(parsed, stdout),
        #[cfg(target_os = "linux")]
        "find" => cleanup::find::run(parsed, stdout),
        #[cfg(target_os = "linux")]
        "agent" => cleanup::agent::run(parsed, stdout),
        #[cfg(target_os = "linux")]
        "builds" => cleanup::builds::run(parsed, stdout),
        #[cfg(target_os = "linux")]
        "projects" => projects::cmd_projects(parsed, stdout),
        "cleanup" if cleanup_inventory::requested(parsed) => cleanup_inventory::run(parsed, stdout),
        #[cfg(target_os = "linux")]
        "cleanup" => cleanup::cmd_cleanup(parsed, stdout),
        "protect" => protect_verb::cmd_protect(parsed, stdout),
        "restore-files" => restore_files_verb::cmd_restore_files(parsed, stdout),
        "materialize" => materialize_verb::cmd_materialize(parsed, stdout),
        "heads" => {
            let opened = resolve_store(parsed)?;
            let against = parsed.flag("against").unwrap_or("main");
            let listing = answers::list_heads_answer(&opened.store, against)?;
            let lines = heads_view::heads_lines(&opened, &listing, parsed.flag_bool("all"));
            emit(parsed, &listing, &lines, stdout)?;
            Ok(0)
        }
        "log" => {
            let opened = resolve_store(parsed)?;
            let limit = parse_limit(parsed)?;
            let result = opened.store.log(
                parsed.positional.first().map(String::as_str),
                limit,
                parsed.flag_bool("all"),
                now_ms(),
            )?;
            let lines = log_view::log_lines(&opened.store, &result, now_ms());
            emit(parsed, &result, &lines, stdout)?;
            Ok(0)
        }
        "journal" => {
            let opened = resolve_store(parsed)?;
            let limit = parse_limit(parsed)?;
            let view = opened
                .store
                .journal
                .history(limit, parsed.flag_bool("all"), now_ms())?;
            // The `history` key is kept for --json consumers that already
            // read it; the window rides alongside rather than reshaping what
            // was there.
            let mut payload = JsonObject::from([
                ("history", JsonValue::Array(view.entries)),
                ("window", view.window.to_json()),
            ]);
            if !view.damaged_lines.is_empty() {
                let lines = view.damaged_lines.iter();
                payload.set(
                    "damaged_lines",
                    JsonValue::Array(lines.map(|line| JsonValue::Int(*line as i64)).collect()),
                );
            }
            let payload = JsonValue::Object(payload);
            emit(parsed, &payload, &render::journal_lines(&payload), stdout)?;
            Ok(0)
        }
        "show" => {
            let opened = resolve_store(parsed)?;
            let result =
                answers::show_answer(&opened.store, parsed.positional.first().map(String::as_str))?;
            emit(parsed, &result, &render::show_lines(&result), stdout)?;
            Ok(0)
        }
        "graph" => {
            let opened = resolve_store(parsed)?;
            let detail = parsed.flag("detail").unwrap_or("full");
            let budget = match parsed.flag("budget") {
                None => DEFAULT_GRAPH_BUDGET_BYTES,
                Some(raw) => {
                    let parsed_budget = raw.parse::<f64>().unwrap_or(f64::NAN);
                    if !parsed_budget.is_finite() {
                        return Err(refusal(
                            "cli/usage",
                            format!(
                                "--budget takes a number of bytes; got {}",
                                stringify_json(&JsonValue::from(raw))
                                    .unwrap_or_else(|_| raw.to_string())
                            ),
                            JsonObject::from([("budget", JsonValue::from(raw))]),
                        )
                        .into());
                    }
                    // Rust's float→int cast saturates; a negative budget
                    // becomes 0 and `read_graph` refuses `graph/bad-budget`
                    // loudly rather than wrapping.
                    parsed_budget as u64
                }
            };
            let result = opened.store.graph(now_ms(), detail, budget)?;
            emit(parsed, &result, &render::render_graph(&result), stdout)?;
            Ok(0)
        }
        "verify" => {
            let opened = resolve_store(parsed).map_err(verify_error)?;
            // Verification writes nothing. The exit code distinguishes
            // intact (0), damaged (1), and a scan that is inconclusive or
            // encounters an unsupported schema (3).
            let verdict = verify_store(
                &opened.store,
                !parsed.flag_bool("quick"), // MUTANT:cli-verify-ignores-quick
                now_ms,
            )
            .map_err(|error| verify_error(error.into()))?;
            emit(parsed, &verdict, &render_verify(&verdict), stdout)?;
            let state = verdict
                .as_object()
                .and_then(|v| v.get("state"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            if state == VERIFY_DAMAGED {
                return Ok(1); // MUTANT:cli-verify-exits-zero-on-damage
            }
            if matches!(state, VERIFY_CANNOT_TELL | VERIFY_UNKNOWN_SCHEMA) {
                return Ok(3); // MUTANT:cli-verify-cannot-tell-exits-zero
            }
            Ok(0)
        }
        "prove" => {
            let opened = resolve_store(parsed)?;
            // DOES THIS CHECKPOINT ACTUALLY COME BACK — the rehearsal. It
            // writes only the scratch it restores into (never the store,
            // never your tree), and its EXIT CODE is the answer: 0 proved,
            // 1 not-proved, 3 cannot-tell. The live tree is READ for the
            // last comparison and never written; --no-tree skips even that.
            let into = parsed.flag("into").map(std::path::PathBuf::from);
            let root = if parsed.flag_bool("no-tree") {
                None
            } else {
                match parsed.flag("root") {
                    Some(raw) => Some(std::path::PathBuf::from(raw)),
                    None => Some(store::default_tree_root(parsed)?),
                }
            };
            let result = prove_checkpoint(
                &opened.store,
                parsed.positional.first().map(String::as_str),
                into.as_deref(),
                parsed.flag_bool("keep"), // MUTANT:cli-prove-ignores-into is the --into read above
                root.as_deref(),
                now_ms,
            )?;
            emit(parsed, &result, &render_prove(&result), stdout)?;
            let state = result
                .as_object()
                .and_then(|v| v.get("state"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            if state == NOT_PROVED {
                return Ok(1); // MUTANT:cli-prove-exits-zero-when-unproved
            }
            if state == PROVE_CANNOT_TELL {
                return Ok(3); // MUTANT:cli-prove-cannot-tell-exits-zero
            }
            Ok(0)
        }
        "ids" => {
            let opened = resolve_store(parsed)?;
            let result = answers::ids_answer(&opened.store)?;
            let mut lines = Vec::new();
            for row in result.as_array().unwrap_or(&[]) {
                let object = row.as_object();
                let id = object
                    .and_then(|o| o.get("id"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                match object.and_then(|o| o.get("error")) {
                    Some(error) => lines.push(format!(
                        "{id}  ERROR [{}] {}",
                        error
                            .as_object()
                            .and_then(|e| e.get("code"))
                            .and_then(JsonValue::as_str)
                            .unwrap_or(""),
                        error
                            .as_object()
                            .and_then(|e| e.get("message"))
                            .and_then(JsonValue::as_str)
                            .unwrap_or("")
                    )),
                    None => lines.push(format!(
                        "{}  {}  {}",
                        object
                            .and_then(|o| o.get("short_serial"))
                            .and_then(JsonValue::as_str)
                            .unwrap_or(""),
                        id,
                        object
                            .and_then(|o| o.get("ts"))
                            .and_then(JsonValue::as_str)
                            .unwrap_or("")
                    )),
                }
            }
            emit(parsed, &result, &lines, stdout)?;
            Ok(0)
        }
        "reachability" => {
            let opened = resolve_store(parsed)?;
            let result = answers::reachability_answer(&opened.store, now_ms())?;
            let mut lines = Vec::new();
            let roots = result.as_object().and_then(|r| r.get("roots"));
            match roots.and_then(|r| r.as_object()) {
                Some(roots) if roots.get("complete") == Some(&JsonValue::Bool(true)) => {
                    let count = roots
                        .get("roots")
                        .and_then(JsonValue::as_array)
                        .map(|r| r.len())
                        .unwrap_or(0);
                    lines.push(format!("{count} root(s)"));
                }
                Some(roots) => lines.push(format!(
                    "roots: CANNOT TELL — {}",
                    roots
                        .get("reason")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                )),
                None => {}
            }
            let reachable = result.as_object().and_then(|r| r.get("reachable"));
            match reachable.and_then(|r| r.as_object()) {
                Some(reach) if reach.get("complete") == Some(&JsonValue::Bool(true)) => {
                    let records = reach
                        .get("records")
                        .and_then(JsonValue::as_int)
                        .unwrap_or(0);
                    let objects = reach
                        .get("objects")
                        .and_then(JsonValue::as_array)
                        .map(|o| o.len())
                        .unwrap_or(0);
                    let bytes: i64 = reach
                        .get("objects")
                        .and_then(JsonValue::as_array)
                        .unwrap_or(&[])
                        .iter()
                        .filter_map(|o| {
                            o.as_object()
                                .and_then(|o| o.get("bytes"))
                                .and_then(JsonValue::as_int)
                        })
                        .sum();
                    lines.push(format!(
                        "{records} record(s), {objects} object(s), {} reachable",
                        emit::bytes(bytes as f64)
                    ));
                }
                Some(reach) if reach.get("skipped").is_some() => {
                    lines.push("walk skipped: root set incomplete".to_string());
                }
                Some(reach) => lines.push(format!(
                    "reachable: CANNOT TELL — {}",
                    reach
                        .get("reason")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                )),
                None => {}
            }
            emit(parsed, &result, &lines, stdout)?;
            Ok(0)
        }
        other => Err(unknown_command(other)),
    }
}

fn into_io(err: std::io::Error) -> CliError {
    CliError::from(err)
}

/// Run the CLI against explicit streams (the testable entry).
///
/// Under `--json` the verb's stdout is held until the outcome is known, so an
/// open stdout receives exactly one document: the verb's own on success, or the
/// refusal envelope (see [`refusal`]) on a refusal. Without `--json` output
/// streams as it is produced and a refusal is a plain line on stderr.
pub fn run_with(argv: &[String], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    run_streams(argv, stdout, stderr, false)
}

// Only the process entry point may prompt. A library caller supplying
// arbitrary output writers must never read answers from the user's tty.
fn run_streams(
    argv: &[String],
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    can_prompt: bool,
) -> i32 {
    let mut stdout = Output::new(stdout);
    let mut stderr = Output::new(stderr);
    let code = run_verb(argv, &mut stdout, &mut stderr, can_prompt);
    // Warnings raised after a verb's work was done (a lock release that could
    // not take its guard) never change the result, but they are not silent.
    for warning in checkpoint_store::take_late_warnings() {
        let _ = writeln!(stderr, "warning: {warning}");
    }
    code
}

fn run_verb(
    argv: &[String],
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    can_prompt: bool,
) -> i32 {
    if let Some(code) = version::answer(argv, stdout, stderr) {
        return code;
    }
    if !refusal::json_requested(argv) {
        return match dispatch(argv, stdout, can_prompt) {
            Ok(code) => code,
            Err(err) => refusal::report_text(&err, stdout, stderr),
        };
    }
    let mut held: Vec<u8> = Vec::new();
    match dispatch(argv, &mut held, false) {
        Ok(code) => {
            if let Err(err) = stdout.write_all(&held).and_then(|()| stdout.flush()) {
                let _ = writeln!(stderr, "ckpt: could not write to stdout: {err}");
                return 1;
            }
            code
        }
        Err(err) => refusal::report_json(&err, &held, stdout, stderr),
    }
}

/// Run the CLI on the process's raw arguments (without the program name).
/// An argument that is not UTF-8 cannot be a command, a ref, a path ckpt
/// records or a message, and Rust's own `args()` would panic on it: it is a
/// usage error instead, and nothing runs.
pub fn run_os(args: Vec<std::ffi::OsString>) -> i32 {
    let mut argv: Vec<String> = Vec::with_capacity(args.len());
    let mut bad: Option<(usize, String)> = None;
    for (index, arg) in args.iter().enumerate() {
        match arg.to_str() {
            Some(text) => argv.push(text.to_string()),
            None => {
                let lossy = arg.to_string_lossy().into_owned();
                if bad.is_none() {
                    bad = Some((index + 1, lossy.clone()));
                }
                argv.push(lossy);
            }
        }
    }
    let Some((position, shown)) = bad else {
        return run(&argv);
    };
    let err: CliError = refusal(
        "cli/argument-not-utf8",
        format!(
            "argument {position} is not valid UTF-8 (it reads {shown:?}); ckpt takes text \
             arguments only. Nothing was done."
        ),
        JsonObject::from([
            ("position", JsonValue::Int(position as i64)),
            ("lossy", JsonValue::from(shown.as_str())),
        ]),
    )
    .into();
    let json = refusal::json_requested(&argv);
    let mut stdout = Output::new(std::io::stdout().lock());
    let mut stderr = Output::new(std::io::stderr().lock());
    if json {
        refusal::report_json(&err, &[], &mut stdout, &mut stderr)
    } else {
        refusal::report_text(&err, &mut stdout, &mut stderr)
    }
}

/// Run the CLI against the process streams.
pub fn run(argv: &[String]) -> i32 {
    use std::io::IsTerminal;
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    let can_prompt = stdout.is_terminal() && std::io::stdin().is_terminal();
    run_streams(argv, &mut stdout, &mut stderr, can_prompt)
}
