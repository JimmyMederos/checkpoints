//! Private ENV-only `restore` argv and presentation adapter.

use std::io::Write;

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_verbs::{
    restore_env, EnvApplyOutcome, EnvRestoreOutcome, EnvRestoreProvider, EnvRestoreRequest,
};

use crate::answers::plan_restore_json;
use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::CliError;

struct ProcessProvider;

impl EnvRestoreProvider for ProcessProvider {
    fn name(&self) -> &str {
        "process"
    }
    fn scope(&self) -> &str {
        "process"
    }
    fn can_write(&self) -> bool {
        true
    }
    fn apply(&self, patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        Ok(EnvApplyOutcome {
            applied: patch.len() as i64,
            patch: patch.clone(),
            note: Some("process-scope restore returns an env patch for the next child process; no parent shell is mutated".to_string()),
        })
    }
}

struct ReadOnlyProvider {
    name: &'static str,
    scope: &'static str,
}

impl EnvRestoreProvider for ReadOnlyProvider {
    fn name(&self) -> &str {
        self.name
    }
    fn scope(&self) -> &str {
        self.scope
    }
    fn can_write(&self) -> bool {
        false
    }
    fn apply(&self, _patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        unreachable!("read-only providers are never applied")
    }
}

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn plan_payload(outcome: &EnvRestoreOutcome) -> JsonValue {
    let plan = plan_restore_json(&outcome.plan);
    let mut object = JsonObject::from([
        ("from", outcome.from.to_json()),
        ("record", JsonValue::Object(outcome.record.value().clone())),
        ("capture", outcome.capture.clone()),
    ]);
    for (key, value) in plan.as_object().expect("plan object").iter() {
        object.set(key, value.clone());
    }
    object.set("notices", JsonValue::Array(outcome.notices.clone()));
    object.set(
        "would_apply",
        JsonValue::Array(
            outcome
                .would_apply
                .iter()
                .map(|row| {
                    JsonValue::Object(JsonObject::from([
                        ("lane", JsonValue::from(row.lane.as_str())),
                        ("entry", row.entry.clone()),
                    ]))
                })
                .collect(),
        ),
    );
    object.set(
        "deferred_to_another_verb",
        JsonValue::Array(outcome.deferred.clone()),
    );
    JsonValue::Object(object)
}

fn redacted_success(outcome: &EnvRestoreOutcome) -> JsonValue {
    let applied = outcome
        .applied
        .iter()
        .map(|row| {
            let mut object = row.as_object().expect("applied row").clone();
            let mut names: Vec<String> = object
                .get("patch")
                .and_then(JsonValue::as_object)
                .map(|patch| patch.keys().map(str::to_string).collect())
                .unwrap_or_default();
            names.sort_by(|a, b| utf16_cmp(a, b));
            object.remove("patch");
            object.set(
                "names",
                JsonValue::Array(
                    names
                        .iter()
                        .map(|name| JsonValue::from(name.as_str()))
                        .collect(),
                ),
            );
            object.set("values_redacted", JsonValue::Bool(true));
            JsonValue::Object(object)
        })
        .collect();
    JsonValue::Object(JsonObject::from([
        ("applied", JsonValue::Array(applied)),
        ("reported", JsonValue::Array(outcome.reported.clone())),
        ("skipped", JsonValue::Array(outcome.skipped.clone())),
        ("capture", outcome.capture.clone()),
    ]))
}

fn notice_message(notice: &JsonValue) -> Option<&str> {
    field(notice, "message").and_then(JsonValue::as_str)
}

/// `restore` command: ENV only, no filesystem restore ceremony.
pub(crate) fn cmd_restore(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let (opened, key) = crate::open(parsed)?;
    let lanes: Option<Vec<String>> = parsed
        .flag("lanes")
        .map(|raw| raw.split(',').map(str::to_string).collect());
    let scopes: Option<Vec<String>> = parsed.flag("scopes").map(|raw| {
        raw.split(',')
            .map(|scope| scope.trim().to_string())
            .collect()
    });
    let process = ProcessProvider;
    let toolchain = ReadOnlyProvider {
        name: "toolchain",
        scope: "toolchain",
    };
    let shell = ReadOnlyProvider {
        name: "shell",
        scope: "shell",
    };
    let user = ReadOnlyProvider {
        name: "windows-user",
        scope: "user",
    };
    let machine = ReadOnlyProvider {
        name: "windows-machine",
        scope: "machine",
    };
    let providers: Vec<&dyn EnvRestoreProvider> =
        vec![&process, &shell, &user, &machine, &toolchain];
    let outcome = checkpoint_reconcile::restore_command::with_recovery_store(&opened.root, || {
        restore_env(
            &opened.store,
            &EnvRestoreRequest {
                reference: parsed.positional.first().map(String::as_str),
                lanes: lanes.as_deref(),
                scopes: scopes.as_deref(),
                providers: &providers,
                key_provider: key
                    .as_ref()
                    .map(|provider| provider as &dyn checkpoint_integrity::envelope::KeyProvider),
                dry_run: parsed.flag_bool("dry-run"),
            },
        )
    })?;

    if parsed.flag_bool("dry-run") {
        let payload = plan_payload(&outcome);
        let mut lines = vec![format!(
            "would apply: {}",
            if outcome.would_apply.is_empty() {
                "(nothing)".to_string()
            } else {
                outcome
                    .would_apply
                    .iter()
                    .map(|row| row.lane.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        )];
        for row in &outcome.deferred {
            let lane = field(row, "lane").and_then(JsonValue::as_str).unwrap_or("");
            let reason = field(row, "reason")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let remedy = field(row, "remedy").and_then(JsonValue::as_str);
            lines.push(format!(
                "-- {lane}: {reason}{}",
                remedy
                    .map(|value| format!(" — {value}"))
                    .unwrap_or_default()
            ));
        }
        lines.extend(
            outcome
                .plan
                .excluded
                .iter()
                .map(|row| format!("excluded {}: {}", row.lane, row.reason.as_str())),
        );
        lines.extend(outcome.notices.iter().map(|notice| {
            format!(
                "{} {}",
                if field(notice, "level").and_then(JsonValue::as_str) == Some("loud") {
                    "!!"
                } else {
                    "--"
                },
                field(notice, "message")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
            )
        }));
        emit(parsed, &payload, &lines, stdout)?;
        return Ok(0);
    }
    if outcome.would_apply.is_empty() {
        let payload = plan_payload(&outcome);
        let mut lines = vec!["nothing restorable was selected".to_string()];
        for row in &outcome.deferred {
            let lane = field(row, "lane").and_then(JsonValue::as_str).unwrap_or("");
            let reason = field(row, "reason")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let remedy = field(row, "remedy").and_then(JsonValue::as_str);
            lines.push(format!(
                "-- {lane}: {reason}{}",
                remedy
                    .map(|value| format!(" — {value}"))
                    .unwrap_or_default()
            ));
        }
        lines.extend(
            outcome
                .notices
                .iter()
                .filter_map(notice_message)
                .map(str::to_string),
        );
        emit(parsed, &payload, &lines, stdout)?;
        return Ok(0);
    }

    let payload = redacted_success(&outcome);
    let mut lines = Vec::new();
    if let Some(capture) = outcome.capture.as_object() {
        if let (Some(id), Some(at)) = (capture.get("capture_id"), capture.get("captured_at")) {
            lines.push(format!(
                "env capture {} taken {}",
                checkpoint_format::js::js_string(id),
                checkpoint_format::js::js_string(at)
            ));
        }
        if let Some(notices) = capture.get("notices").and_then(JsonValue::as_array) {
            lines.extend(
                notices
                    .iter()
                    .filter_map(notice_message)
                    .map(|message| format!("!! {message}")),
            );
        }
    }
    lines.extend(outcome.applied.iter().map(|row| {
        let scope = field(row, "scope")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let provider = field(row, "provider")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let count = field(row, "applied")
            .and_then(JsonValue::as_int)
            .unwrap_or(0);
        let note = field(row, "note").and_then(JsonValue::as_str);
        format!(
            "applied {scope}/{provider}: {count} entries{}",
            note.map(|value| format!(" ({value})")).unwrap_or_default()
        )
    }));
    lines.extend(outcome.reported.iter().map(|row| {
        format!(
            "REPORT-ONLY {}/{}: {} entries — {}",
            field(row, "scope")
                .and_then(JsonValue::as_str)
                .unwrap_or(""),
            field(row, "provider")
                .and_then(JsonValue::as_str)
                .unwrap_or(""),
            field(row, "entry_count")
                .and_then(JsonValue::as_int)
                .unwrap_or(0),
            field(row, "reason")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
        )
    }));
    lines.extend(outcome.skipped.iter().map(|row| {
        format!(
            "skipped {}/{}: {}",
            field(row, "scope")
                .and_then(JsonValue::as_str)
                .unwrap_or(""),
            field(row, "provider")
                .and_then(JsonValue::as_str)
                .unwrap_or(""),
            field(row, "reason")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
        )
    }));
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}
