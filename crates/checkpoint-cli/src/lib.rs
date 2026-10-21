//! `ckpt` — the CLI over the checkpoint nucleus (Lane G of the
//! Rust rebuild), now carrying both the read-only views AND the mutating
//! verbs behind Gate 4 Finding 2's real product ceremony.
//!
//! Verbs: `heads`, `log`, `journal`, `show`, `graph`, `verify`, `prove`,
//! plus the two Rust-added diagnostics `ids` and `reachability` (the lane C
//! `records` / `reachability` answer shapes — they have no JS CLI
//! counterpart). The mutation surface is deliberately MINIMAL: exactly the
//! restore ceremony plus the certified head/travel parity slices (`init`,
//! `save --files`, `restore-files`, `fork`, `delete`, `overwrite`, `undo`,
//! `redo`, `load`, `take`) run through the real store, capture, and materializer
//! lanes. The read-only `size-report` uses capture's live-tree accounting and
//! `diff` uses checkpoint-diff's bounded comparison engine; ENV-only `restore`
//! is certified, and `gc` completes the frozen command set. `prove` writes
//! only the scratch directory it rehearses into (operator-named via `--into`,
//! or a temporary one it removes).
//!
//! Ported from `packages/checkpoint-engine/bin/checkpoint.mjs` (frozen
//! package tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`): `parseArgs`,
//! the key loading, `emit`/`summarizeDetail`/`bytes` and the per-verb text
//! renders. The top-level refusal reporter is no longer a port: see
//! [`refusal`] and `docs/CLI.md` for the exit codes and the `--json` envelope.
//!
//! ## Documented divergences from the JS CLI
//!
//! - **Never mints.** `resolveStore` in the JS opens through `openStore`,
//!   which creates a missing store as a side effect. An absent `store.json`
//!   here is the `cli/no-project` refusal (exit 1), never a new store.
//! - **History-view `--limit` is typed.** History commands require a whole
//!   number and refuse invalid input with `cli/usage`. `size-report --limit`
//!   deliberately follows frozen JavaScript `Number(...)` and array-slice
//!   semantics, including NaN, fractions, radix values and infinities.
//! - **No stack traces.** A non-typed failure (raw I/O) prints its message,
//!   not a JS stack; the exit code is still 1.
//! - **`CHECKPOINT_RS_NOW_MS`** (epoch ms) is a test-only clock override for
//!   the windowed views; it is not part of the operator surface.

#![forbid(unsafe_code)]

pub mod answers;
pub mod args;
mod diff_verb;
mod discover;
pub mod emit;
mod file_verbs;
mod gc_verb;
mod head_verbs;
mod heads_view;
mod log_view;
pub mod mutations;
pub mod refusal;
pub mod render;
mod report_verbs;
mod restore_verb;
pub mod store;
mod travel_verbs;
mod upgrade_verb;
mod ws_reclaim_verbs;
mod ws_registry_verbs;
mod ws_verbs;

use std::io::Write;

use checkpoint_format::canonical::stringify_json;
use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::graph::DEFAULT_GRAPH_BUDGET_BYTES;
use checkpoint_integrity::prove::{prove_checkpoint, render_prove, NOT_PROVED, PROVE_CANNOT_TELL};
use checkpoint_integrity::verify::{
    render_verify, verify_store, VERIFY_CANNOT_TELL, VERIFY_DAMAGED,
};
use checkpoint_integrity::KeyProvider;

use crate::args::{parse_args, ParsedArgs};
use crate::emit::{emit, pretty};
use crate::store::{load_key_provider, now_ms, resolve_store, CliError};

/// The verbs this binary carries — read-only views over the nucleus PLUS
/// the mutation verbs the restore-ceremony gesture needs (see the MUTATION
/// VERBS section). Everything else the JS CLI prints lands here as
/// `unknown command` (exit 2), exactly as an unrecognized verb does in JS.
const USAGE: &str = "ckpt — views over a checkpoint store (immutable records, movable heads)

  ckpt heads     [--against <name>]
  ckpt log       [<ref>] [--limit <n>] [--all]
  ckpt journal   [--limit <n>] [--all]
  ckpt show      [<ref>]
  ckpt graph     [--detail lines|full] [--budget <bytes>]
  ckpt verify    [--quick] [--key-file <path>]
  ckpt prove     [<ref>] [--into <dir>] [--keep] [--no-tree] [--root <dir>]

  Rust-added diagnostics (no JS CLI counterpart; wire shapes are the lane C
  `records` / `reachability` answer shapes):
  ckpt ids           every record, read — a torn record's refusal IS its row
  ckpt reachability  the collector's roots + reachability walk

  MUTATION VERBS — exactly the ones the restore-ceremony gesture needs. Save
  takes --root explicitly; restore-files and load default to the working
  directory and remain guarded by captured root identity:
  ckpt init          [--store <dir>] [--root <dir>] --project <id>
  ckpt save          [--store <dir>] --files --root <dir> [--allow-unchanged]
  ckpt fork          [<checkpoint-or-head>] [<new-head>] [--load] --yes
  ckpt delete        <head> [--force]
  ckpt overwrite     <head> <checkpoint-or-head> --yes
  ckpt undo          [--escalate]
  ckpt redo
  ckpt load          <head> [--at <serial>] [--root <dir>] [--dry-run] --yes
  ckpt take          <ref> [--root <dir>] [--dry-run|--yes] -- <paths>...
  ckpt size-report   [--root <dir>] [--store <dir>] [--limit <number>]
  ckpt diff          [<from>] [<to>] [--since-fork] [--detail files|hunks]
                              [--budget <bytes>] [--context <lines>] [--root <dir>]
                              [--] <paths>...
  ckpt restore       [<ref>] [--scopes <csv>] [--lanes <csv>] [--dry-run]
  ckpt gc            [--dry-run] [--yes]
  ckpt upgrade       [--store <dir>] [--repack] [--dry-run]
                     bring a schema 1.x store (loose objects only) to schema
                     2.0, which may hold packs. Rewrites store.json under the
                     store lock, durably; --repack also moves the loose objects
                     smaller than 1 MiB into packs, deleting each loose file
                     only after the pack is durable and the object has been
                     read back from it and re-hashed. Safe to interrupt and
                     run again. Older ckpt binaries REFUSE a 2.0 store, so
                     upgrade every machine that opens it first. --dry-run
                     reports what would change and writes nothing.
  ckpt restore-files [<ref>] [--root <dir>] --dry-run   # ALWAYS FIRST
  then, once you have READ the plan:  ... --yes [--confirm-unusual]

  init also writes a starter .ckptignore at the project root (--root, default
  the working directory) when it has none and recognises a toolchain there
  (Cargo.toml: target/, package.json: node_modules/, ...). It never overwrites
  one. Everything not listed in .ckptignore is saved.

  WORKSPACES:
  ckpt ws status     [<path>] [--store <dir>] [--json]
                     what is valuable in a working tree: project data,
                     git-tracked, ignored (.ckptignore) and cannot-tell, the
                     git facts, and whether the store's head already holds it.
                     <path> defaults to the working directory and the store
                     to <path>/.checkpoints. Exit 0, or 3 when a path could
                     not be read. Writes nothing to the tree.
  ckpt ws adopt      [<path>] [--name <name>] [--store <dir>] [--json]
                     register an existing working tree (a git worktree, a
                     clone an agent made) in the store's workspace registry.
                     Nothing is moved or changed except one marker file,
                     .checkpoint-workspace, written in the tree. Idempotent;
                     a tree that moved is followed, a copied one gets its
                     own identity. <path> defaults to the working directory,
                     the store to ./.checkpoints.
  ckpt ws list       [--status] [--store <dir>] [--json]
                     every registered workspace with a cheap health check
                     (path present, marker agrees). A vanished tree stays
                     listed as MISSING. --status adds the full `ws status`
                     of each present tree (a tree walk per workspace).
                     Exit 0, or 3 when a registry file was unreadable or a
                     status could not be completed.

  ckpt ws save       <name|id|path> [--store <dir>] [--json]
                     checkpoint the workspace's project data (everything its
                     .ckptignore does not name: the tree's own, else the
                     project's) onto the workspace's head
                     in the store, with the machinery `ckpt save` uses. An
                     unchanged tree writes nothing. Needs the store to have a
                     current head already (save the project first).
  ckpt ws reclaim    <name|id|path> [--dry-run] [--yes] [--keep-branch]
                     [--store <dir>] [--json]
                     delete a workspace's whole tree, safely: its project data
                     is saved to the workspace's head and verified (every
                     object read back and hashed, the tree re-compared) BEFORE
                     anything is deleted; what .ckptignore names (build output)
                     is freed without rescue and its bytes are printed first.
                     --dry-run prints that plan and writes nothing; without
                     --yes it prints it and refuses. Refuses when a path
                     cannot be read (exit 3), when git commits would be lost
                     (unpushed commits: push, or --keep-branch for a linked
                     worktree, whose commits stay in the shared repository; a
                     standalone clone cannot keep anything: push first),
                     stashes or a merge/rebase in a clone, or nested
                     repositories. The tree is renamed into a same-volume
                     trash area (<parent>/.ckpt-trash/), deleted through an open
                     handle, and the record in the registry goes ready ->
                     reclaiming -> reclaimed. A reclaim that stopped is
                     finished by running the same command again. Restore a
                     reclaimed workspace from its rescue head with
                     `ckpt restore-files <head> --root <empty dir> --yes`.

  DESTRUCTIVE PATHS SAY SO FIRST. restore-files deletes every file not in
  the checkpoint (the files lane is manifest-authoritative). --dry-run
  prints the measured delete set and touches nothing; without --yes the run
  refuses with the same measured consequence in hand; even with --yes a
  delete of work no checkpoint ever captured demands --confirm-unusual on
  top. The pre-restore tree is rescued onto its own head BEFORE anything
  is deleted, and restoring never moves your current line.

  IS MY STORE INTACT — verify reads every record, every head, and every
  object referenced by either, RE-HASHES the bytes, and reports what it
  found. THREE ANSWERS, NEVER TWO, and the exit code carries them:
  0 INTACT, 1 DAMAGED, 3 CANNOT TELL. --quick CANNOT PRINT THE WORD INTACT:
  presence only, and an object it did not read is reported cannot-tell.

  DOES IT COME BACK — prove rehearses the real restore into a scratch
  directory (never your tree), reads every file back off the disk, and
  RE-HASHES it against the manifest. Exit 0 PROVED, 1 NOT PROVED,
  3 CANNOT TELL. --into must be empty or absent; omit it and a temporary
  directory is used and removed (unless --keep). The working tree is only
  ever READ, for the closing comparison; --no-tree skips even that.

  --json          machine-readable output (JSON.stringify(value, null, 2))
  --store <dir>   store root (default .checkpoints)
  --lock-timeout <secs>
                  how long a verb that writes waits for another writer to
                  finish before giving up (default 30; 0 = do not wait;
                  also CKPT_LOCK_TIMEOUT, the flag wins). Writers take the
                  store lock one at a time for the moment it takes to publish
                  a record, so parallel saves simply queue.

  EXIT CODES   0 ok  ·  1 refused (nothing was changed)  ·  2 unknown command
               3 CANNOT TELL (verify, prove, ws status: something could not
               be read)  ·  4 STORE BUSY: another writer held the lock for the
               whole --lock-timeout; nothing was changed, run it again
  --all           history views only: include entries older than the 30-day window
  --key-file <p>  key for opening sealed ENV values during verify (or
                  CHECKPOINT_ENV_KEY); 32 raw bytes is used as-is, anything
                  else is stretched with scrypt against the store's own salt";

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
/// refuse invalid input; `size-report` has its own frozen JavaScript Number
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

/// The shared open: resolve the store (never minting) and load the key
/// provider — every verb does both, exactly as the JS `resolveStore` loads
/// the key for every command.
pub(crate) fn open(
    flags: &ParsedArgs,
) -> Result<
    (
        store::OpenedStore,
        Option<checkpoint_integrity::StaticKeyProvider>,
    ),
    CliError,
> {
    let opened = resolve_store(flags)?;
    let key = load_key_provider(flags, &opened.config)?;
    Ok((opened, key))
}

fn dispatch(argv: &[String], stdout: &mut impl Write) -> Result<i32, CliError> {
    let parsed = parse_args(argv)?;

    if parsed.command == "help" || parsed.flag_bool("help") {
        if parsed.flag_bool("json") {
            let document = JsonValue::Object(JsonObject::from([("usage", JsonValue::from(USAGE))]));
            writeln!(stdout, "{}", pretty(&document)?).map_err(into_io)?;
        } else {
            writeln!(stdout, "{USAGE}").map_err(into_io)?;
        }
        return Ok(0);
    }
    args::reject_unknown_flags(&parsed)?;

    // Every verb that takes the store lock waits for it, this long. The
    // policy is the calling thread's, for the length of the command.
    let _lock_wait = checkpoint_store::set_lock_wait(Some(lock_timeout(&parsed)?));

    match parsed.command.as_str() {
        "init" => mutations::cmd_init(&parsed, stdout),
        "save" => mutations::cmd_save(&parsed, stdout),
        "fork" => head_verbs::cmd_fork(&parsed, stdout),
        "delete" => head_verbs::cmd_delete(&parsed, stdout),
        "overwrite" => head_verbs::cmd_overwrite(&parsed, stdout),
        "undo" => travel_verbs::cmd_undo(&parsed, stdout),
        "redo" => travel_verbs::cmd_redo(&parsed, stdout),
        "load" => file_verbs::cmd_load(&parsed, stdout),
        "take" => file_verbs::cmd_take(&parsed, stdout),
        "size-report" => report_verbs::cmd_size_report(&parsed, stdout),
        "diff" => diff_verb::cmd_diff(&parsed, stdout),
        "restore" => restore_verb::cmd_restore(&parsed, stdout),
        "gc" => gc_verb::cmd_gc(&parsed, stdout),
        "upgrade" => upgrade_verb::cmd_upgrade(&parsed, stdout),
        "ws" => ws_verbs::cmd_ws(&parsed, stdout),
        "restore-files" => mutations::cmd_restore_files(&parsed, stdout),
        "heads" => {
            let (opened, _) = open(&parsed)?;
            let against = parsed.flag("against").unwrap_or("main");
            let listing = answers::list_heads_answer(&opened.store, against)?;
            let lines = heads_view::heads_lines(&opened, &listing, parsed.flag_bool("all"));
            emit(&parsed, &listing, &lines, stdout)?;
            Ok(0)
        }
        "log" => {
            let (opened, _) = open(&parsed)?;
            let limit = parse_limit(&parsed)?;
            let result = opened.store.log(
                parsed.positional.first().map(String::as_str),
                limit,
                parsed.flag_bool("all"),
                now_ms(),
            )?;
            let lines = log_view::log_lines(&opened.store, &result, now_ms());
            emit(&parsed, &result, &lines, stdout)?;
            Ok(0)
        }
        "journal" => {
            let (opened, _) = open(&parsed)?;
            let limit = parse_limit(&parsed)?;
            let view = opened
                .store
                .journal
                .history(limit, parsed.flag_bool("all"), now_ms())?;
            // The `history` key is kept for --json consumers that already
            // read it; the window rides alongside rather than reshaping what
            // was there.
            let payload = JsonValue::Object(JsonObject::from([
                ("history", JsonValue::Array(view.entries)),
                ("window", view.window.to_json()),
            ]));
            emit(&parsed, &payload, &render::journal_lines(&payload), stdout)?;
            Ok(0)
        }
        "show" => {
            let (opened, _) = open(&parsed)?;
            let result =
                answers::show_answer(&opened.store, parsed.positional.first().map(String::as_str))?;
            emit(&parsed, &result, &render::show_lines(&result), stdout)?;
            Ok(0)
        }
        "graph" => {
            let (opened, _) = open(&parsed)?;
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
            emit(&parsed, &result, &render::render_graph(&result), stdout)?;
            Ok(0)
        }
        "verify" => {
            let (opened, key) = open(&parsed)?;
            // THE TRUST VERB. It writes nothing, and its EXIT CODE is the
            // answer: 0 intact, 1 damaged, 3 cannot-tell. Three answers need
            // three codes; folding cannot-tell into either of the others is
            // exactly the guess this verb exists to refuse.
            let verdict = verify_store(
                &opened.store,
                key.as_ref().map(|provider| provider as &dyn KeyProvider),
                !parsed.flag_bool("quick"), // MUTANT:cli-verify-ignores-quick
                now_ms,
            )?;
            emit(&parsed, &verdict, &render_verify(&verdict), stdout)?;
            let state = verdict
                .as_object()
                .and_then(|v| v.get("state"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            if state == VERIFY_DAMAGED {
                return Ok(1); // MUTANT:cli-verify-exits-zero-on-damage
            }
            if state == VERIFY_CANNOT_TELL {
                return Ok(3); // MUTANT:cli-verify-cannot-tell-exits-zero
            }
            Ok(0)
        }
        "prove" => {
            let (opened, _) = open(&parsed)?;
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
                    None => Some(std::env::current_dir().map_err(into_io)?),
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
            emit(&parsed, &result, &render_prove(&result), stdout)?;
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
            let (opened, _) = open(&parsed)?;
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
            emit(&parsed, &result, &lines, stdout)?;
            Ok(0)
        }
        "reachability" => {
            let (opened, _) = open(&parsed)?;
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
            emit(&parsed, &result, &lines, stdout)?;
            Ok(0)
        }
        other => Err(refusal(
            "cli/unknown-command",
            format!("unknown command: {other}"),
            JsonObject::from([
                ("command", JsonValue::from(other)),
                (
                    "hint",
                    JsonValue::from("run `ckpt --help` to list the commands"),
                ),
            ]),
        )
        .into()),
    }
}

fn into_io(err: std::io::Error) -> CliError {
    CliError::from(err)
}

/// Run the CLI against explicit streams (the testable entry).
///
/// Under `--json` the verb's stdout is held until the outcome is known, so
/// stdout is always exactly one document: the verb's own on success, or the
/// refusal envelope (see [`refusal`]) on a refusal. Without `--json` output
/// streams as it is produced and a refusal is a plain line on stderr.
pub fn run_with(argv: &[String], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let code = run_verb(argv, stdout, stderr);
    // Warnings raised after a verb's work was done (a lock release that could
    // not take its guard) never change the result, but they are not silent.
    for warning in checkpoint_store::take_late_warnings() {
        let _ = writeln!(stderr, "warning: {warning}");
    }
    code
}

fn run_verb(argv: &[String], stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    if !refusal::json_requested(argv) {
        return match dispatch(argv, stdout) {
            Ok(code) => code,
            Err(err) => refusal::report_text(&err, stdout, stderr),
        };
    }
    let mut held: Vec<u8> = Vec::new();
    match dispatch(argv, &mut held) {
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

/// Run the CLI against the process streams.
pub fn run(argv: &[String]) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_with(argv, &mut stdout, &mut stderr)
}
