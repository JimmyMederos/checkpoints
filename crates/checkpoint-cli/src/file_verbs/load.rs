use std::io::Write;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_store::Publisher;
use checkpoint_verbs::load::{load_save_file, LoadOutcome, Notice};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::mutations::now_epoch_ms;
use crate::store::CliError;

fn nullable(value: Option<&str>) -> JsonValue {
    value.map(JsonValue::from).unwrap_or(JsonValue::Null)
}

fn notice_json(notice: &Notice) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("level", JsonValue::from(notice.level)),
        ("code", JsonValue::from(notice.code)),
        ("message", JsonValue::from(notice.message.as_str())),
    ]))
}

fn files_json(outcome: &LoadOutcome) -> Result<JsonValue, checkpoint_format::CheckpointError> {
    let mut files = JsonObject::from([
        ("state", JsonValue::from(outcome.files_state)),
        (
            "root",
            outcome
                .announcement
                .as_ref()
                .map(|announcement| JsonValue::from(announcement.root.as_str()))
                .unwrap_or(JsonValue::Null),
        ),
    ]);
    if let Some(notice) = outcome
        .notices
        .iter()
        .find(|notice| notice.code.starts_with("load/files-"))
    {
        files.set("notice", notice_json(notice));
    }
    if let Some(announcement) = outcome.announcement.as_ref() {
        files.set(
            "announcement",
            checkpoint_verbs::consequence_wrap::announcement(announcement)?,
        );
    }
    if let Some(assessment) = outcome.assessment.as_ref() {
        files.set(
            "assessment",
            checkpoint_verbs::consequence_wrap::assessment(assessment)?,
        );
    }
    if let Some(rescue_ref) = outcome.rescue_ref.as_deref() {
        files.set("rescue_ref", JsonValue::from(rescue_ref));
        files.set("rescue_head", nullable(outcome.rescue_head.as_deref()));
    }
    if let Some(summary) = outcome.summary.as_ref() {
        files.set("summary", JsonValue::Object(summary.clone()));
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
    let (opened, _) = crate::open(parsed)?;
    let publisher = Publisher::open(&opened.root)?;
    let root = parsed
        .flag("root")
        .map(std::path::PathBuf::from)
        .unwrap_or(std::env::current_dir()?);
    let outcome = load_save_file(
        &publisher,
        now_epoch_ms,
        parsed.positional.first().map(String::as_str).unwrap_or(""),
        Some(&root),
        parsed.flag("at"),
        parsed.flag_bool("yes"),
        parsed.flag_bool("confirm-unusual"),
        parsed.flag_bool("accept-different-root"),
        parsed.flag_bool("dry-run"),
        DEFAULT_DELETE_THRESHOLDS,
    )?;
    let value = payload(&outcome)?;
    let lines = if outcome.dry_run {
        let mut lines = outcome.lines.clone();
        lines.push(String::new());
        lines.push("nothing was changed — this was a dry run".to_string());
        lines
    } else {
        let mut lines = vec![format!(
            "now playing {}",
            outcome.current.as_deref().unwrap_or_default()
        )];
        if outcome.files_state == "restored" {
            let summary = outcome.summary.as_ref().expect("restored load summary");
            let count = |key| summary.get(key).and_then(JsonValue::as_int).unwrap_or(0);
            lines.push(format!(
                "rescued the pre-load tree as checkpoint {} BEFORE deleting anything",
                outcome.rescue_ref.as_deref().unwrap_or_default()
            ));
            lines.push(format!(
                "deleted {} file(s), wrote {} ({} of them OVERWRITING {} bytes of changed content), verified {} already correct",
                count("deleted"), count("written"), count("announced_overwrites"),
                count("announced_overwrite_bytes"), count("verified")
            ));
        }
        lines
    };
    emit(parsed, &value, &lines, stdout)?;
    Ok(0)
}
