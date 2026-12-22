use std::io::Write;

use checkpoint_format::layout::layout;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_verbs::interrupted::RestoreRun;
use checkpoint_verbs::take::{take_from_store, TakeOutcome};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::CliError;

fn payload(outcome: &TakeOutcome) -> Result<JsonValue, checkpoint_format::CheckpointError> {
    let mut announcement = checkpoint_verbs::consequence_wrap::frozen_announcement(
        outcome.announcement.as_ref().expect("take announcement"),
        Some(&outcome.root_override),
    )?;
    checkpoint_reconcile::consequence_json::record_kept_by_run(
        &mut announcement,
        &outcome.kept_dirs,
    );
    let assessment = checkpoint_verbs::consequence_wrap::assessment(
        outcome.assessment.as_ref().expect("take assessment"),
    )?;
    let per_selector = JsonValue::Array(
        outcome
            .per_selector
            .iter()
            .map(|(selector, count)| {
                JsonValue::Object(JsonObject::from([
                    ("selector", JsonValue::from(selector.as_str())),
                    ("matched", JsonValue::Int(*count as i64)),
                ]))
            })
            .collect(),
    );
    let strings = |values: &[String]| {
        JsonValue::Array(
            values
                .iter()
                .map(|value| JsonValue::from(value.as_str()))
                .collect(),
        )
    };
    let mut value = JsonObject::new();
    if outcome.dry_run {
        value.set("dry_run", JsonValue::Bool(true));
    }
    value.set("from", JsonValue::Object(outcome.from.clone()));
    value.set("root", JsonValue::from(outcome.root.display().to_string()));
    value.set("selectors", strings(&outcome.selectors));
    value.set("per_selector", per_selector);
    value.set("taking", strings(&outcome.taking));
    value.set("deletes", JsonValue::Int(outcome.deletes as i64));
    value.set("left_alone", strings(&outcome.left_alone));
    value.set("announcement", announcement);
    value.set("assessment", assessment);
    value.set("sentence", JsonValue::from(outcome.sentence.as_str()));
    if !outcome.dry_run {
        value.set(
            "rescue_ref",
            JsonValue::from(outcome.rescue_ref.as_deref().unwrap_or_default()),
        );
        value.set(
            "rescue_head",
            outcome
                .rescue_head
                .as_deref()
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null),
        );
        value.set(
            "summary",
            JsonValue::Object(outcome.summary.clone().expect("take summary")),
        );
    }
    value.set("lines", strings(&outcome.lines));
    crate::emit::set_notices(&mut value, &outcome.notices);
    Ok(JsonValue::Object(value))
}

pub(crate) fn cmd_take(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    if let Some(resolution) = super::resolution_flag(parsed, "take")? {
        return super::cmd_resolve(parsed, "take", resolution, stdout);
    }
    let opened = crate::store::resolve_store(parsed)?;
    let root = parsed
        .flag("root")
        .map(std::path::PathBuf::from)
        .unwrap_or(std::env::current_dir()?);
    let paths: Vec<&str> = parsed.rest.iter().map(String::as_str).collect();
    let outcome = take_from_store(
        &layout(&opened.root),
        parsed.positional.first().map(String::as_str).unwrap_or(""),
        Some(&root),
        &paths,
        parsed.flag_bool("yes"),
        parsed.flag_bool("confirm-unusual"),
        parsed.flag_bool("accept-different-root"),
        parsed.flag_bool("dry-run"),
        DEFAULT_DELETE_THRESHOLDS,
        &RestoreRun::default(),
    )?;
    render_take(parsed, &outcome, None, None, stdout)
}

/// Print a take's result. `resolution` is `continue` or `abort` when this was
/// `ckpt take --continue` / `--abort`; `headline` opens the text.
pub(super) fn render_take(
    parsed: &ParsedArgs,
    outcome: &TakeOutcome,
    resolution: Option<&str>,
    headline: Option<&str>,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let mut value = payload(outcome)?;
    if let (Some(resolution), JsonValue::Object(object)) = (resolution, &mut value) {
        object.set("resolution", JsonValue::from(resolution));
    }
    let mut lines = outcome.lines.clone();
    if let Some(headline) = headline {
        lines.insert(0, headline.to_string());
    }
    emit(parsed, &value, &lines, stdout)?;
    Ok(0)
}
