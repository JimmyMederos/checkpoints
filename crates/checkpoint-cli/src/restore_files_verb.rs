//! `ckpt restore-files`: argv and presentation over
//! `checkpoint_verbs::restore_files` (and, with `--continue` / `--abort`, over
//! `file_verbs::resolve`).

use std::io::Write;
use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::layout::layout;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_reconcile::announce::{
    render_announcement, DeleteThresholds, DEFAULT_DELETE_THRESHOLDS,
};
use checkpoint_reconcile::consequence_json::{announcement_json, assessment_json};
use checkpoint_reconcile::restore_command::{preview_hint, Destination, Root};
use checkpoint_verbs::interrupted::RestoreRun;
use checkpoint_verbs::restore_files::{
    restore_files_from_store, RestoreFilesFromStore, RestoreFilesOutcome,
};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::CliError;

pub(crate) const RESTORE_THRESHOLDS: DeleteThresholds = DEFAULT_DELETE_THRESHOLDS;

fn flatten(err: checkpoint_history::error::Error) -> CheckpointError {
    err.into_checkpoint("store read")
}

/// What a `--continue` / `--abort` run says about itself, on top of what the
/// plain verb says.
pub(crate) struct Resolving<'a> {
    /// `ckpt restore-files --continue`, as the person would type it.
    pub(crate) command: &'a str,
    /// `continue` or `abort`.
    pub(crate) resolution: &'a str,
    /// The line that opens the result: what was finished or undone.
    pub(crate) headline: &'a str,
}

/// `restore-files [<ref>] [--root <dir>] [--dry-run] [--yes] [--confirm-unusual]`
/// and `restore-files --continue | --abort`.
///
/// The composition order is the law, shared with load.rs:
///
/// 1. store and key opening precede verb work;
/// 2. root defaults to cwd and the composite ref is resolved head-first;
/// 3. LiveTreeAuthority acquired FIRST over the named root;
/// 4. build_restore_plan through the shared bridge; witnessed source_tip;
/// 5. measured consequence via the SAME dry derivation everywhere — printed
///    by --dry-run unchanged, refused with (`cli/no-confirmation`) when no
///    --yes, executed only behind a consent token whose unusual gate falls
///    out of assess_delete_set.
pub fn cmd_restore_files(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    if let Some(resolution) = crate::file_verbs::resolution_flag(parsed, "restore-files")? {
        return crate::file_verbs::cmd_resolve(parsed, "restore-files", resolution, stdout);
    }
    // The destructive target defaults to cwd. `--root` remains an
    // explicit override, but omission is not a refusal on this verb.
    let positional_ref = parsed.positional.first().map(String::as_str);

    // Every store verb loads the key before its own validation/work, even
    // when this FILES operation will not consume it.
    let opened = crate::store::resolve_store(parsed)?;
    let root_raw = match parsed.flag("root") {
        Some(root) => std::path::PathBuf::from(root),
        None => std::env::current_dir()?,
    };

    // Composite resolution is the history owner's exact `readLane` prelude:
    // current/default for null, then head-first, then record id/serial.
    let resolved = opened.store.resolve(positional_ref).map_err(flatten)?;
    let target_root = checkpoint_capture::walk::lexical_resolve(&root_raw);
    let outcome = restore_files_from_store(&RestoreFilesFromStore {
        store: &layout(&opened.root),
        source_id: &resolved.id,
        source_head: resolved.head.as_deref(),
        reference: positional_ref.unwrap_or(""),
        root: &target_root,
        accept_different_root: parsed.flag_bool("accept-different-root"),
        dry_run: parsed.flag_bool("dry-run"),
        yes: parsed.flag_bool("yes"),
        confirm_unusual: parsed.flag_bool("confirm-unusual"),
        thresholds: RESTORE_THRESHOLDS,
        run: &RestoreRun::default(),
    })?;
    let recover = checkpoint_reconcile::restore_command::with_recovery_store(&opened.root, || {
        preview_hint(
            "restore-files",
            positional_ref,
            None,
            Destination {
                root: Some(Root::for_preview(&root_raw)),
                accept_different_root: parsed.flag_bool("accept-different-root"),
                ..Destination::default()
            },
        )
    });
    present(parsed, &outcome, &recover, None, stdout)
}

/// Print what a restore-files run measured and did, or refuse for want of
/// `--yes`. Shared by the plain verb and by `--continue` / `--abort`.
pub(crate) fn present(
    parsed: &ParsedArgs,
    outcome: &RestoreFilesOutcome,
    recover: &str,
    resolving: Option<&Resolving<'_>>,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let target_root = &outcome.target_root;
    let resolution = resolving.map(|r| r.resolution);

    if parsed.flag_bool("dry-run") {
        // PRINT IT UNCHANGED + the two trailing lines; touch nothing.
        let mut lines = Vec::new();
        if let Some(r) = resolving {
            lines.push(format!("would {} (dry run): {}", r.resolution, r.headline));
        }
        lines.extend(outcome.rendered.clone());
        lines.push(String::new());
        lines.push("nothing was changed — this was a dry run".to_string());
        emit(
            parsed,
            &consequence_payload(outcome, None, target_root, true, resolution)?,
            &lines,
            stdout,
        )?;
        return Ok(0);
    }

    let Some(executed) = &outcome.executed else {
        // CONSEQUENCE BEFORE CONSENT: the already-measured objects ride in
        // the detail itself — never a reduced summary of them. A person reads
        // them as the same lines a dry run prints (a refusal is a single plain
        // line on stderr and no longer carries a JSON blob); under --json the
        // envelope's details carry them whole.
        if !parsed.flag_bool("json") {
            for line in &outcome.rendered {
                writeln!(stdout, "{line}").map_err(CliError::from)?;
            }
        }
        let detail = JsonObject::from([
            (
                "consequence",
                JsonValue::Object(JsonObject::from([
                    ("announcement", announcement_json(&outcome.announcement)?),
                    ("assessment", assessment_json(&outcome.assessment)?),
                ])),
            ),
            ("recover", JsonValue::from(recover)),
        ]);
        let message = match resolving {
            _ if outcome.scoped => "restore-files applies only to the recorded selection. \
                 Re-run with --yes once you have read the plan"
                .to_string(),
            Some(r) => format!(
                "{} changes the tree the way a new restore-files would: files not in the \
                 checkpoint are DELETED and files that differ are OVERWRITTEN; re-run with \
                 --yes once you have read the plan",
                r.command
            ),
            None => "restore-files DELETES files not in the checkpoint; re-run with --yes once \
                     you have read the plan"
                .to_string(),
        };
        return Err(refusal("cli/no-confirmation", message, detail).into());
    };

    // THE TWO SUCCESS LINES, BYTE-EXACT.
    // Both destructive numbers: `wrote` merges creates with replacements and
    // only one of those cost the user anything. The parenthetical prints
    // ALWAYS (the ECMAScript template interpolates unconditionally), 0/0 included.
    let post = &executed.announcement;
    let summary_line = format!(
        "deleted {} file(s), wrote {} ({} of them OVERWRITING {} bytes of changed content), verified {} already correct; the plan listed {} file(s) to delete",
        executed.deleted.len(),
        executed.written.len(),
        post.overwrite_count(),
        post.overwrite_bytes(),
        executed.verified.len() - executed.mode_repaired.len(),
        post.count(),
    );
    let rescue_ref = checkpoint_reconcile::rescue_ref_or_none(executed.rescue_ref.clone());
    let rescue_line = match resolving {
        None => checkpoint_reconcile::rescue_sentence(
            "pre-restore",
            rescue_ref.as_deref(),
            "BEFORE deleting anything",
        ),
        Some(_) => match rescue_ref.as_deref() {
            Some(rescue_ref) if outcome.scoped => format!(
                "rescued the selected paths as they were just now (changes made since the stop \
                 included) as checkpoint {rescue_ref} BEFORE deleting anything"
            ),
            Some(rescue_ref) => format!(
                "rescued the tree exactly as it was just now (changes made since the stop \
                 included) as checkpoint {rescue_ref} BEFORE deleting anything"
            ),
            None => "nothing the restore would replace was present, so there was nothing to \
                     rescue"
                .to_string(),
        },
    };
    // THE CONSENT ECHO: a dry run renders the
    // announcement, but a cross-root restore has accepted
    // something out of the ordinary — so the renderer's own DIFFERENT ROOT
    // announcement rides the result screen here rather than being reduced
    // to silence once --yes is given. Ordinary same-root runs print only
    // the two success lines.
    let mut lines = Vec::new();
    if let Some(r) = resolving {
        lines.push(r.headline.to_string());
    }
    if outcome.cross_root {
        lines.extend(render_announcement(
            &executed.announcement,
            &outcome.assessment,
        ));
        lines.push(String::new());
    }
    lines.push(rescue_line);
    lines.push(summary_line);
    if !outcome.cross_root {
        lines.extend(checkpoint_reconcile::announce::render_inert(
            &executed.announcement.inert_by_boundary,
        ));
    }
    lines.extend(checkpoint_reconcile::announce::render_modes_set(
        &executed.mode_repaired,
    ));
    lines.extend(checkpoint_reconcile::announce::render_kept_by_run(
        &executed.kept_dirs,
    ));
    emit(
        parsed,
        &consequence_payload(outcome, Some(executed), target_root, false, resolution)?,
        &lines,
        stdout,
    )?;
    Ok(0)
}

/// The machine payload (--json): announcement + assessment always; the
/// executed numbers when this was a real run — never a fabricated one.
fn consequence_payload(
    outcome: &RestoreFilesOutcome,
    executed: Option<&checkpoint_reconcile::execute::ExecuteOutcome>,
    target_root: &Path,
    dry_run: bool,
    resolution: Option<&str>,
) -> Result<JsonValue, CheckpointError> {
    let announcement = &outcome.announcement;
    let mut o = JsonObject::from([
        ("root", JsonValue::from(target_root.display().to_string())),
        ("dry_run", JsonValue::Bool(dry_run)),
        ("announcement", announcement_json(announcement)?),
        ("assessment", assessment_json(&outcome.assessment)?),
    ]);
    if let Some(resolution) = resolution {
        o.set("resolution", JsonValue::from(resolution));
    }
    if let Some(executed) = executed {
        if let Some(announcement) = o.get("announcement").cloned() {
            let mut announcement = announcement;
            checkpoint_reconcile::consequence_json::record_kept_by_run(
                &mut announcement,
                &executed.kept_dirs,
            );
            o.set("announcement", announcement);
        }
        let list = |rows: &[String]| {
            JsonValue::Array(rows.iter().map(|p| JsonValue::from(p.as_str())).collect())
        };
        o.set("deleted", list(&executed.deleted));
        o.set("written", list(&executed.written));
        o.set("verified", list(&executed.verified));
        o.set(
            "rescue_ref",
            match checkpoint_reconcile::rescue_ref_or_none(executed.rescue_ref.clone()) {
                Some(r) => JsonValue::from(r),
                None => JsonValue::Null,
            },
        );
        o.set(
            "rescue_head",
            match &executed.rescue_head {
                Some(h) => JsonValue::from(h.as_str()),
                None => JsonValue::Null,
            },
        );
        o.set(
            "summary",
            JsonValue::Object(JsonObject::from([
                ("deleted", JsonValue::Int(executed.deleted.len() as i64)),
                ("written", JsonValue::Int(executed.written.len() as i64)),
                (
                    "announced_overwrites",
                    JsonValue::Int(announcement.overwrite_count() as i64),
                ),
                (
                    "announced_overwrite_bytes",
                    JsonValue::Int(announcement.overwrite_bytes() as i64),
                ),
                ("verified", JsonValue::Int(executed.verified.len() as i64)),
                ("announced", JsonValue::Int(announcement.count() as i64)),
                (
                    "mode_repaired",
                    JsonValue::Int(executed.mode_repaired.len() as i64),
                ),
                (
                    "mode_unclaimed",
                    JsonValue::Int(executed.mode_unclaimed.len() as i64),
                ),
                (
                    "mode_unenforceable",
                    JsonValue::Int(executed.mode_unenforceable.len() as i64),
                ),
            ])),
        );
    }
    crate::emit::set_notices(&mut o, &outcome.notices);
    Ok(JsonValue::Object(o))
}
