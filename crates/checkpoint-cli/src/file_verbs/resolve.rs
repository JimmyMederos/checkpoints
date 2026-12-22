//! `ckpt load|take|restore-files --continue` and `--abort`: the two ways out of
//! an interrupted restore, run by the person, never by ckpt on its own.
//!
//! They hang on the verb that was interrupted, the way `git rebase --continue`
//! hangs on `rebase`, and for the same reason: the flags mean "carry on with the
//! operation of this name that I started", and a `take` and a `load` leave
//! different things half done. Each verb accepts the two flags and refuses a
//! record that another verb left (`restore/wrong-verb-for-record`), naming the
//! command that does resolve it.
//!
//! Neither flag replays anything. Each reads the record for two facts only
//! (where the restore was going, and the rescue copy taken before it began),
//! then does what a new `load`, `take` or `restore-files` into that directory
//! would do: it looks at the tree as it is now, probes the files, shows the
//! measured plan, asks for `--yes`, saves what it would replace on a new rescue
//! head and only then changes anything. See `docs/HAZARDS.md` R1 to R12.

use std::io::Write;

use checkpoint_format::error::refusal;
use checkpoint_format::layout::layout;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_verbs::interrupted::{
    abort_from_store, check_root_exists, continue_from_store, open_restore, OpenRestore,
    Resolution, RestoreRun,
};
use checkpoint_verbs::load::load_from_store;
use checkpoint_verbs::restore_files::{restore_files_from_store, RestoreFilesFromStore};
use checkpoint_verbs::take::take_from_store;

use crate::args::ParsedArgs;
use crate::mutations::now_epoch_ms;
use crate::restore_files_verb::{present, Resolving, RESTORE_THRESHOLDS};
use crate::store::CliError;

use super::load::render_load;
use super::take::render_take;

fn usage(message: String) -> CliError {
    refusal("cli/usage", message, JsonObject::new()).into()
}

/// Which resolution, if any, the command line asks for. `--continue` and
/// `--abort` carry no operands: the record says what the restore was moving to
/// and where, and a `<ref>` or `--root` typed beside them could only disagree.
pub(crate) fn resolution_flag(
    parsed: &ParsedArgs,
    verb: &str,
) -> Result<Option<Resolution>, CliError> {
    let resolution = match (parsed.flag_bool("continue"), parsed.flag_bool("abort")) {
        (false, false) => return Ok(None),
        (true, true) => {
            return Err(usage(
                "--continue and --abort are two different answers about the same interrupted \
                 restore; give one"
                    .to_string(),
            ))
        }
        (true, false) => Resolution::Continue,
        (false, true) => Resolution::Abort,
    };
    if !parsed.positional.is_empty()
        || !parsed.rest.is_empty()
        || parsed.flag("root").is_some()
        || parsed.flag("at").is_some()
    {
        let flag = resolution.flag();
        return Err(usage(format!(
            "{flag} takes no <ref>, paths, --root or --at: the record of the \
             interrupted restore says what it was moving to and into which directory. \
             To preview recovery, use the {verb} verb with {flag}, --dry-run, and the \
             original store's absolute path with --store."
        )));
    }
    Ok(Some(resolution))
}

/// A refusal to confirm names the command that was run, not the plain verb.
fn recover_with(error: CliError, preview_hint: &str) -> CliError {
    match error {
        CliError::Checkpoint(mut error) if error.code == "ceremony/confirmation-required" => {
            error.detail.set("recover", JsonValue::from(preview_hint));
            CliError::Checkpoint(error)
        }
        other => other,
    }
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

fn headline(open: &OpenRestore, resolution: Resolution, command: &str) -> String {
    let root = open.root();
    let lineage = &open.lineage;
    match resolution {
        Resolution::Continue => format!(
            "{command}: finishing the interrupted {} into {}, moving it to \"{}\" (checkpoint \
             {})",
            lineage.target.verb,
            root.display(),
            lineage.target.target_ref,
            short(&lineage.target.target_id)
        ),
        Resolution::Abort => abort_headline(open, command),
    }
}

/// The heads this record keeps, oldest first, one per line: what was saved
/// before the restore began and before each later pass.
fn rescues_kept(open: &OpenRestore) -> Vec<String> {
    let mut lines = Vec::new();
    // A rescue is recorded as `<head>@<serial>`; the checkpoint is the serial
    // (whole, never cut: `short` would print the first eight letters of the
    // head's NAME), or the whole reference when it has no `@`.
    let checkpoint_of = |rescue_ref: &str| match rescue_ref.rsplit_once('@') {
        Some((_, serial)) => serial.to_string(),
        None => rescue_ref.to_string(),
    };
    let named = |head: Option<&str>, rescue_ref: &str| match head {
        Some(head) if !head.is_empty() => {
            format!("head \"{head}\" (checkpoint {})", checkpoint_of(rescue_ref))
        }
        _ => format!("checkpoint {}", checkpoint_of(rescue_ref)),
    };
    if open.intent.rescue_ref != checkpoint_reconcile::NOTHING_TO_RESCUE {
        lines.push(format!(
            "  before the restore began: {}",
            named(open.intent.rescue_head.as_deref(), &open.intent.rescue_ref)
        ));
    }
    for (index, note) in open.lineage.later_rescues.iter().enumerate() {
        lines.push(format!(
            "  before pass {} of --continue/--abort began: {}",
            index + 2,
            named(note.rescue_head.as_deref(), &note.rescue_ref)
        ));
    }
    lines
}

/// What `--abort` says it is about to do, exactly: what it puts back, what it
/// leaves, and the rescues that exist. A take never deletes, so aborting one
/// leaves what it created; a directory that held nothing has no copy to put
/// back from. The target checkpoint is never called "the rescue copy".
fn abort_headline(open: &OpenRestore, command: &str) -> String {
    let lineage = &open.lineage;
    let root = open.root();
    let verb = &lineage.target.verb;
    let mut lines = Vec::new();
    match (&lineage.rescue_id, &lineage.target.scope) {
        // A take into a directory that held nothing: nothing to put back from.
        (None, Some(paths)) if verb == "take" => lines.push(format!(
            "{command}: aborting the interrupted take into {}. The directory held nothing before \
             the take began, so there is no rescue copy to put anything back from, and a take \
             never deletes: the file(s) it already wrote ({} path(s) were being taken) are LEFT \
             where they are and named below. This only ends the interrupted take, so that save \
             and the restore verbs work again; remove those files yourself if you want the \
             directory empty",
            root.display(),
            paths.len(),
        )),
        (Some(id), Some(paths)) if verb == "take" => lines.push(format!(
            "{command}: aborting the interrupted take into {}. It puts the {} path(s) the take \
             was taking back as they were before it began, from the rescue copy (checkpoint {}); \
             a file the take created that the rescue copy does not hold is LEFT where it is and \
             named below (a take never deletes); every other file in the directory is not touched",
            root.display(),
            paths.len(),
            short(id),
        )),
        (None, Some(_)) => lines.push(format!(
            "{command}: aborting the interrupted {verb} into {}. There was nothing to \
             rescue in the selection. The undo removes files the restore planned to \
             write within that selection, after rescuing their current state.",
            root.display(),
        )),
        (Some(id), Some(_)) => lines.push(format!(
            "{command}: aborting the interrupted {verb} into {}. The undo uses rescue \
             checkpoint {} within the recorded selection.",
            root.display(),
            short(id),
        )),
        (None, None) => lines.push(format!(
            "{command}: aborting the interrupted {verb} into {}. The directory held nothing \
             before it began, so there is no rescue copy: it removes what the restore wrote \
             (after saving whatever is there now on a new rescue head)",
            root.display(),
        )),
        (Some(id), None) => lines.push(format!(
            "{command}: aborting the interrupted {verb} into {}, putting the tree back as it was \
             before it began (rescue copy: checkpoint {})",
            root.display(),
            short(id),
        )),
    }
    let kept = rescues_kept(open);
    if !kept.is_empty() {
        lines.push("rescues already kept for this restore:".to_string());
        lines.extend(kept);
    }
    lines.join("\n")
}

/// Run `--continue` or `--abort` for `verb`.
pub(crate) fn cmd_resolve(
    parsed: &ParsedArgs,
    verb: &str,
    resolution: Resolution,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let opened = crate::store::resolve_store(parsed)?;
    checkpoint_reconcile::restore_command::with_recovery_store(&opened.root, || {
        resolve_in_store(parsed, verb, resolution, &opened.root, stdout)
    })
}

fn resolve_in_store(
    parsed: &ParsedArgs,
    verb: &str,
    resolution: Resolution,
    store_root: &std::path::Path,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let store = layout(store_root);
    let yes = parsed.flag_bool("yes");
    let confirm_unusual = parsed.flag_bool("confirm-unusual");
    let dry_run = parsed.flag_bool("dry-run");
    let retry_flags: Vec<_> = [
        dry_run.then_some("--dry-run"),
        yes.then_some("--yes"),
        confirm_unusual.then_some("--confirm-unusual"),
    ]
    .into_iter()
    .flatten()
    .collect();
    // Everything below is a look until the restore itself starts: the record,
    // then the sources it names, are read and checked first.
    let open = open_restore(store_root, verb, resolution, &retry_flags)?;
    check_root_exists(&open, resolution, &retry_flags)?;
    let root = open.root();
    let run: RestoreRun = match resolution {
        Resolution::Continue => {
            let mut run = continue_from_store(&store, &open)?;
            // And what was built since.
            let now = crate::mutations::restore_into(&root, store_root)?;
            run.left_out.extend(now.left_out);
            run
        }
        Resolution::Abort => abort_from_store(&store, &open)?,
    };
    let accept_different_root = parsed.flag_bool("accept-different-root");
    let command = resolution.render(verb, &[], accept_different_root);
    let name = match resolution {
        Resolution::Continue => "continue",
        Resolution::Abort => "abort",
    };
    let command_label = command.copyable().unwrap_or(name);
    let headline = headline(&open, resolution, command_label);
    let target = &open.lineage.target;
    let preview_hint = checkpoint_reconcile::restore_command::preview_hint(
        verb,
        resolution.checkpoint(&open.intent),
        Some(resolution.flag()),
        checkpoint_reconcile::restore_command::Destination {
            accept_different_root,
            ..Default::default()
        },
    );

    match (verb, resolution) {
        ("load", Resolution::Continue) => {
            let outcome = load_from_store(
                &store,
                now_epoch_ms,
                target.target_head.as_deref().unwrap_or_default(),
                Some(&root),
                None,
                yes,
                confirm_unusual,
                accept_different_root,
                dry_run,
                DEFAULT_DELETE_THRESHOLDS,
                &run,
            )
            .map_err(|e| recover_with(e.into(), &preview_hint))?;
            render_load(parsed, &outcome, Some((name, &headline)), stdout)
        }
        ("take", _) => {
            // Continue takes from the target; abort takes the same paths back
            // from the rescue copy (the run names which, by exact id).
            let reference = match resolution {
                Resolution::Continue => target.target_ref.clone(),
                Resolution::Abort if run.empty_source => {
                    "nothing (the directory held nothing before the take began)".to_string()
                }
                // The verb adds the rescue checkpoint's short id after this.
                Resolution::Abort => {
                    "the rescue copy taken before the interrupted take began".to_string()
                }
            };
            let outcome = take_from_store(
                &store,
                &reference,
                Some(&root),
                &[],
                yes,
                confirm_unusual,
                accept_different_root,
                dry_run,
                DEFAULT_DELETE_THRESHOLDS,
                &run,
            )
            .map_err(|e| recover_with(e.into(), &preview_hint))?;
            render_take(parsed, &outcome, Some(name), Some(&headline), stdout)
        }
        // `restore-files` of either kind, and an abort of a `load` (a load
        // moves the pointer only after the files, so an interrupted one has
        // nothing to undo there: the files go back, nothing else).
        _ => {
            let source_id = run.source_id.clone().unwrap_or_default();
            let reference = match resolution {
                Resolution::Continue => target.target_ref.clone(),
                Resolution::Abort => format!("rescue copy {}", short(&source_id)),
            };
            let outcome = restore_files_from_store(&RestoreFilesFromStore {
                store: &store,
                source_id: &source_id,
                source_head: None,
                reference: &reference,
                root: &root,
                accept_different_root,
                dry_run,
                yes,
                confirm_unusual,
                thresholds: RESTORE_THRESHOLDS,
                run: &run,
            })?;
            present(
                parsed,
                &outcome,
                &preview_hint,
                Some(&Resolving {
                    command: command_label,
                    resolution: name,
                    headline: &headline,
                }),
                stdout,
            )
        }
    }
}

#[cfg(test)]
#[test]
fn confirmed_recovery_commands_pass_cli_resolution_validation() {
    for (verb, resolution, expected) in [
        ("take", Resolution::Continue, "ckpt take --continue --yes"),
        (
            "restore-files",
            Resolution::Continue,
            "ckpt restore-files --continue --yes",
        ),
        ("take", Resolution::Abort, "ckpt take --abort --yes"),
    ] {
        let command = resolution.confirmed_command(verb);
        assert_eq!(command, expected);
        let argv = command
            .split_whitespace()
            .skip(1)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let parsed = crate::args::parse_args(&argv).unwrap();
        crate::args::reject_unknown_flags(&parsed).unwrap();
        crate::help::reject_flags_the_command_does_not_take(&parsed).unwrap();
        assert_eq!(parsed.command, verb);
        assert!(parsed.flag_bool("yes"));
        assert_eq!(resolution_flag(&parsed, verb).unwrap(), Some(resolution));
    }
}

#[cfg(test)]
#[test]
fn macos_dispatches_the_printed_restore_recovery_commands() {
    use crate::platform_scope::{refuse_unsupported_verbs_on, Platform};

    for verb in ["load", "restore-files"] {
        for resolution in [Resolution::Continue, Resolution::Abort] {
            for command in [
                resolution.command(verb),
                format!("{} --dry-run", resolution.command(verb)),
                resolution.confirmed_command(verb),
            ] {
                let argv = command
                    .split_whitespace()
                    .skip(1)
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let parsed = crate::args::parse_args(&argv).unwrap();
                crate::args::reject_unknown_flags(&parsed).unwrap();
                crate::help::reject_flags_the_command_does_not_take(&parsed).unwrap();
                assert_eq!(parsed.command, verb);
                assert_eq!(resolution_flag(&parsed, verb).unwrap(), Some(resolution));
                refuse_unsupported_verbs_on(Platform::MacOs, &parsed).unwrap();
            }
        }
    }
}
