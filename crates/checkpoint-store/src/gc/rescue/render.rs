//! Machine payload and human projection for rescue retention.

use super::{CloseKind, RescueOutcome, RescuePlan};
use checkpoint_format::{JsonObject, JsonValue};

/// The `rescue_heads` object of the machine payload.
pub(crate) fn payload(plan: &RescuePlan, outcome: Option<&RescueOutcome>) -> JsonValue {
    let head = |name: &str, id: &str, extra: Option<(&str, JsonValue)>| {
        let mut row = JsonObject::from([
            ("name", JsonValue::from(name)),
            ("checkpoint_id", JsonValue::from(id)),
        ]);
        if let Some((key, value)) = extra {
            row.set(key, value);
        }
        JsonValue::Object(row)
    };
    JsonValue::Object(JsonObject::from([
        ("limit", JsonValue::Int(plan.limit as i64)),
        ("stamped", JsonValue::Int(plan.stamped as i64)),
        ("counted", JsonValue::Int(plan.bounded as i64)),
        (
            "workspace_rescues",
            JsonValue::Object(JsonObject::from([
                ("max_age_days", JsonValue::Int(plan.workspace_days as i64)),
                (
                    "aged_counted",
                    JsonValue::Int(plan.workspace_stamped as i64),
                ),
                ("retained", JsonValue::Int(plan.workspace_retained as i64)),
            ])),
        ),
        (
            "will_close",
            JsonValue::Array(
                plan.close
                    .iter()
                    .map(|row| {
                        head(
                            &row.name,
                            &row.checkpoint_id,
                            Some(("created_at", JsonValue::from(row.created_at.as_str()))),
                        )
                    })
                    .collect(),
            ),
        ),
        (
            "closed",
            JsonValue::Array(
                outcome
                    .map(|o| o.closed.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|(name, id)| head(name, id, None))
                    .collect(),
            ),
        ),
        (
            "skipped",
            JsonValue::Array(
                outcome
                    .map(|o| o.skipped.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|row| {
                        head(
                            &row.name,
                            &row.checkpoint_id,
                            Some(("reason", JsonValue::from(row.reason))),
                        )
                    })
                    .collect(),
            ),
        ),
        (
            "deferred",
            JsonValue::Array(
                outcome
                    .map(|o| o.deferred.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|(name, id)| head(name, id, None))
                    .collect(),
            ),
        ),
        (
            "outside_bound",
            JsonValue::Array(
                plan.outside_bound
                    .iter()
                    .map(|row| {
                        JsonValue::Object(JsonObject::from([
                            ("name", JsonValue::from(row.name.as_str())),
                            ("reason", JsonValue::from(row.reason)),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]))
}

/// Human lines for the dry run (`outcome == None`) or a real run.
pub(crate) fn lines(plan: &RescuePlan, outcome: Option<&RescueOutcome>) -> Vec<String> {
    let mut lines = Vec::new();
    // Of the others the caller says more than is known here.
    let is_rescue = |name: &str| {
        let mut close = plan.close.iter();
        close.any(|row| row.name == name && row.kind != CloseKind::Expired)
    };
    let close: Vec<_> = plan
        .close
        .iter()
        .filter(|row| is_rescue(&row.name))
        .collect();
    match outcome {
        None if !close.is_empty() => {
            let by_age = close
                .iter()
                .filter(|row| row.kind == CloseKind::Age)
                .count();
            lines.push(if by_age == 0 {
                format!(
                    "This run would CLOSE {} rescue head(s): {} counted against a bound of {}, oldest first.",
                    close.len(),
                    plan.bounded,
                    plan.limit
                )
            } else {
                format!(
                    "This run would CLOSE {} rescue head(s): {} beyond the bound of {} (oldest first) and {} workspace rescue(s) older than {} day(s).",
                    close.len(),
                    close.len() - by_age,
                    plan.limit,
                    by_age,
                    plan.workspace_days
                )
            });
            for row in close.iter().take(10) {
                let prefix: String = row.checkpoint_id.chars().take(16).collect();
                lines.push(format!(
                    "  close head {} (at {}, created {}{})",
                    row.name,
                    prefix,
                    row.created_at,
                    if row.kind == CloseKind::Age {
                        ", workspace rescue past its age"
                    } else {
                        ""
                    }
                ));
            }
            if close.len() > 10 {
                lines.push(format!("  ...and {} more", close.len() - 10));
            }
            lines.push(
                "-- closing a head removes its NAME only; its checkpoints are collected once nothing else (other heads, undo history inside the journal horizon) reaches them."
                    .to_string(),
            );
        }
        Some(done) => {
            let closed = done.closed.iter().filter(|(name, _)| is_rescue(name));
            let closed: Vec<_> = closed.collect();
            if !closed.is_empty() {
                lines.push(format!(
                    "CLOSED {} rescue head(s) beyond the bound of {}:",
                    closed.len(),
                    plan.limit
                ));
                for (name, _) in closed.iter().take(10) {
                    lines.push(format!("  {name}"));
                }
                if closed.len() > 10 {
                    lines.push(format!("  ...and {} more", closed.len() - 10));
                }
            }
            for row in &done.skipped {
                lines.push(format!(
                    "-- SKIPPED closing head {}: {} since the plan was made.",
                    row.name,
                    skip_phrase(row.reason)
                ));
            }
            if !done.deferred.is_empty() {
                lines.push(format!(
                    "-- DEFERRED closing {} rescue head(s) to a later run: this run's receipt budget is full.",
                    done.deferred.len()
                ));
            }
        }
        None => {}
    }
    if !plan.outside_bound.is_empty() {
        lines.push(format!(
            "-- {} head(s) are OUTSIDE the rescue bound and were not touched: {}",
            plan.outside_bound.len(),
            plan.outside_bound
                .iter()
                .take(10)
                .map(|row| format!("{} ({})", row.name, row.reason))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines
}

fn skip_phrase(reason: &str) -> &'static str {
    match reason {
        "already-absent" => "it was already gone",
        "tip-moved" => "its tip moved",
        "promoted" => "it was promoted",
        "current" => "it became the current head",
        "in-flight-restore" => "an in-flight restore names it",
        "not-a-rescue-head" => "it is no longer stamped as a rescue head",
        "replaced-since-plan" => "the head file was replaced",
        "bad-name" => "its name is outside the head-name rule",
        _ => "it could not be read",
    }
}
