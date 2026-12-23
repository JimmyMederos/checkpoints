use std::io::Write;

use checkpoint_format::layout::layout;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_verbs::load::{load_from_store, LoadOutcome, Notice};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::mutations::{now_epoch_ms, restore_into};
use crate::store::CliError;

fn nullable(value: Option<&str>) -> JsonValue {
    value.map(JsonValue::from).unwrap_or(JsonValue::Null)
}

fn notice_json(notice: &Notice) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("level", JsonValue::from(notice.level.as_str())),
        ("code", JsonValue::from(notice.code.as_str())),
        ("message", JsonValue::from(notice.message.as_str())),
    ]))
}

fn files_json(outcome: &LoadOutcome) -> Result<JsonValue, checkpoint_format::CheckpointError> {
    let mut files = outcome.files.clone();
    if let Some(rescue_ref) = outcome.rescue_ref.as_deref() {
        files.set("rescue_ref", JsonValue::from(rescue_ref));
        files.set("rescue_head", nullable(outcome.rescue_head.as_deref()));
    } else if outcome.files_state == "restored" {
        // The directory was empty: there was nothing to rescue.
        files.set("rescue_ref", JsonValue::Null);
        files.set("rescue_head", JsonValue::Null);
    }
    if let Some(summary) = outcome.summary.as_ref() {
        files.set("summary", JsonValue::Object(summary.clone()));
    }
    if let Some(announcement) = outcome.announcement.as_ref() {
        let root_override = files
            .get("plan")
            .and_then(JsonValue::as_object)
            .and_then(|plan| plan.get("root_override"));
        let mut frozen =
            checkpoint_verbs::consequence_wrap::frozen_announcement(announcement, root_override)?;
        checkpoint_reconcile::consequence_json::record_kept_by_run(&mut frozen, &outcome.kept_dirs);
        files.set("announcement", frozen);
    }
    if let Some(assessment) = outcome.assessment.as_ref() {
        files.set(
            "assessment",
            checkpoint_verbs::consequence_wrap::assessment(assessment)?,
        );
    }
    Ok(JsonValue::Object(files))
}

fn payload(outcome: &LoadOutcome) -> Result<JsonValue, checkpoint_format::CheckpointError> {
    let notices = JsonValue::Array(outcome.notices.iter().map(notice_json).collect());
    let previous = nullable(outcome.previous.as_deref());
    if outcome.dry_run {
        let mut value = JsonObject::from([
            ("dry_run", JsonValue::Bool(true)),
            ("head", JsonValue::Object(outcome.head.clone())),
            ("previous", previous.clone()),
            (
                "would_load",
                JsonValue::Object(JsonObject::from([
                    ("from", previous),
                    ("to", JsonValue::from(outcome.name.as_str())),
                    ("at", JsonValue::from(outcome.pinned_tip.as_str())),
                ])),
            ),
            ("files", files_json(outcome)?),
        ]);
        if let Some(sentence) = outcome.sentence.as_deref() {
            value.set("sentence", JsonValue::from(sentence));
        }
        value.set("notices", notices);
        value.set(
            "lines",
            JsonValue::Array(
                outcome
                    .lines
                    .iter()
                    .map(|line| JsonValue::from(line.as_str()))
                    .collect(),
            ),
        );
        return Ok(JsonValue::Object(value));
    }

    Ok(JsonValue::Object(JsonObject::from([
        ("head", JsonValue::Object(outcome.head.clone())),
        (
            "current",
            JsonValue::from(outcome.current.as_deref().unwrap_or_default()),
        ),
        ("previous", previous),
        ("notices", notices),
        ("files", files_json(outcome)?),
    ])))
}

pub(crate) fn cmd_load(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    if let Some(resolution) = super::resolution_flag(parsed, "load")? {
        return super::cmd_resolve(parsed, "load", resolution, stdout);
    }
    let opened = crate::store::resolve_store(parsed)?;
    let root = parsed
        .flag("root")
        .map(std::path::PathBuf::from)
        .unwrap_or(std::env::current_dir()?);
    let head = parsed.positional.first().map(String::as_str).unwrap_or("");
    let run = restore_into(&root, &opened.root)?;
    let outcome = checkpoint_reconcile::restore_command::with_recovery_store(&opened.root, || {
        load_from_store(
            &layout(&opened.root),
            now_epoch_ms,
            head,
            Some(&root),
            parsed.flag("at"),
            parsed.flag_bool("yes"),
            parsed.flag_bool("confirm-unusual"),
            parsed.flag_bool("accept-different-root"),
            parsed.flag_bool("dry-run"),
            DEFAULT_DELETE_THRESHOLDS,
            &run,
        )
    })?;
    render_load(parsed, &outcome, None, stdout)
}

/// Print a load's result. `resolving` is `(continue, headline)` when this was
/// `ckpt load --continue`; it adds a key to the document and the headline to
/// the text.
pub(super) fn render_load(
    parsed: &ParsedArgs,
    outcome: &LoadOutcome,
    resolving: Option<(&str, &str)>,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let mut value = payload(outcome)?;
    if let (Some((resolution, _)), JsonValue::Object(object)) = (resolving, &mut value) {
        object.set("resolution", JsonValue::from(resolution));
    }
    let lines = if outcome.dry_run {
        let mut lines = outcome.lines.clone();
        if let Some((_, headline)) = resolving {
            lines.insert(0, headline.to_string());
        }
        lines.push(String::new());
        lines.push("nothing was changed — this was a dry run".to_string());
        lines
    } else {
        let mut lines = vec![format!(
            "current head is {}",
            outcome.current.as_deref().unwrap_or_default()
        )];
        if let Some((_, headline)) = resolving {
            lines.insert(0, format!("done: {headline}"));
        }
        if outcome.files_state == "restored" {
            let summary = outcome.summary.as_ref().expect("restored load summary");
            let count = |key| summary.get(key).and_then(JsonValue::as_int).unwrap_or(0);
            lines.push(checkpoint_reconcile::rescue_sentence(
                "pre-load",
                outcome.rescue_ref.as_deref(),
                "BEFORE deleting anything",
            ));
            lines.push(format!(
                "deleted {} file(s), wrote {} ({} of them OVERWRITING {} bytes of changed content), verified {} already correct",
                count("deleted"), count("written"), count("announced_overwrites"),
                count("announced_overwrite_bytes"), count("verified") - count("mode_repaired")
            ));
            if let Some(announcement) = &outcome.announcement {
                lines.extend(checkpoint_reconcile::announce::render_inert(
                    &announcement.inert_by_boundary,
                ));
            }
            lines.extend(checkpoint_reconcile::announce::render_modes_set(
                &outcome.mode_repaired,
            ));
            lines.extend(checkpoint_reconcile::announce::render_kept_by_run(
                &outcome.kept_dirs,
            ));
        }
        lines
    };
    emit(parsed, &value, &lines, stdout)?;
    Ok(0)
}
