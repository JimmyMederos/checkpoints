//! How a refusal leaves the process, for people and for machines.
//!
//! One typed refusal, three renderings of the same facts:
//!
//! - **exit code** ([`exit_code_for`]): the single place a refusal code
//!   becomes a process status. `1` refused, `2` usage error, `3` cannot tell,
//!   `4` store busy (`lock/timeout`: another writer held the store lock for
//!   the whole `--lock-timeout`; nothing was changed, run it again). `0` is
//!   success and never comes from here.
//! - **plain text** (stderr): `REFUSED [code] message`, then at most one
//!   `hint:` line. The structured detail is not printed; `--json` carries it.
//! - **`--json`** (stdout): the envelope
//!   `{"ok":false,"code","message","exit","details"}`, the ONLY thing on
//!   stdout. The plain-text line still goes to stderr.
//!
//! Success documents are deliberately left as they are (no `ok` key): several
//! are arrays, their shapes are pinned by the conformance corpus, and the exit
//! code already says "success". `ok` is present on, and only on, an envelope.

use std::io::Write;

use checkpoint_format::{parse_json, JsonObject, JsonValue};

use crate::emit::pretty;
use crate::store::CliError;

/// The refusal codes that mean "you called it wrongly", not "it refused".
const USAGE_CODES: [&str; 5] = [
    "cli/argument-not-utf8",
    "cli/usage",
    "cli/flag-missing-value",
    "cli/unknown-flag",
    "cli/unknown-command",
];

/// The refusal codes that mean "I could not find out", not "no": reading
/// version-control state failed, or the mount table could not be read where
/// the answer decides whether anything may be deleted.
/// (The workspace crate owns the `ws/` ones and the integrity crate the
/// `prove/` one, so a verdict and an exit code can never disagree.)
const CANNOT_TELL_CODES: [&str; 4] = [
    "files/mount-table-unreadable",
    "store/config-unreadable",
    "verify/store-unreadable",
    "verify/unknown-store-schema",
];

/// The process exit status for a refusal code. `1` unless the code names a
/// usage error (2), an honest "cannot tell" (3) or a busy store (4).
pub fn exit_code_for(code: &str) -> i32 {
    if USAGE_CODES.contains(&code) {
        2
    } else if CANNOT_TELL_CODES.contains(&code)
        || checkpoint_workspace::reclaim::CANNOT_TELL_CODES.contains(&code)
        || checkpoint_integrity::prove::CANNOT_TELL_CODES.contains(&code)
    {
        3
    } else if code == "lock/timeout" {
        4
    } else {
        1
    }
}

/// Did the caller ask for `--json`? Decided from the raw arguments, so it
/// also holds when the arguments themselves are what failed to parse. A bare
/// `--json` before the operand separator selects the JSON envelope.
pub fn json_requested(argv: &[String]) -> bool {
    argv.iter()
        .take_while(|token| token.as_str() != "--")
        .any(|token| token == "--json")
}

struct Report {
    code: String,
    message: String,
    detail: JsonObject,
    exit: i32,
    loud_notices: Vec<String>,
}

fn describe(err: &CliError) -> Report {
    match err.checkpoint() {
        Some(error) => {
            // A ceremony states its consequence BEFORE the yes — anything
            // alarming about the checkpoint being pointed at belongs on the
            // same screen as the refusal.
            let loud_notices = error
                .detail
                .get("consequence")
                .and_then(JsonValue::as_object)
                .and_then(|c| c.get("capture_notices"))
                .and_then(JsonValue::as_array)
                .map(|notices| {
                    notices
                        .iter()
                        .map(|notice| {
                            let field = |key| {
                                notice
                                    .as_object()
                                    .and_then(|n| n.get(key))
                                    .and_then(JsonValue::as_str)
                            };
                            format!(
                                "{} {}",
                                if field("level") == Some("loud") {
                                    "!!"
                                } else {
                                    "--"
                                },
                                field("message").unwrap_or("")
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            Report {
                code: error.code.to_string(),
                message: error.message.clone(),
                detail: error.detail.clone(),
                exit: exit_code_for(error.code),
                loud_notices,
            }
        }
        // A raw failure (I/O from the history nucleus): its message only, no
        // stack, as before.
        None => Report {
            code: "cli/error".to_string(),
            message: format!("{err:?}"),
            detail: JsonObject::new(),
            exit: 1,
            loud_notices: Vec::new(),
        },
    }
}

/// The hint line, if any: the refusal's own `hint`, plus a pointer to
/// `ckpt --help` for a usage error; otherwise, when there is detail the plain
/// text does not carry, where to get it. Under `--json` the detail is in the
/// envelope on stdout, so "re-run with --json" is not offered.
fn hint(report: &Report, json: bool) -> Option<String> {
    // `recover` is the ceremony refusals' name for the same thing: the next
    // safe command to run.
    let own = ["hint", "recover"]
        .iter()
        .find_map(|key| report.detail.get(key).and_then(JsonValue::as_str))
        .map(str::to_string);
    if report.exit == 2 {
        return Some(match own {
            Some(own) if own.contains("--help") => own,
            Some(own) => format!("{own} (see `ckpt --help`)"),
            None => "see `ckpt --help`".to_string(),
        });
    }
    own.or_else(|| {
        if report.detail.get("confirm_with").is_some() {
            return Some("re-run with --yes to confirm".to_string());
        }
        (!json && !report.detail.is_empty())
            .then(|| "re-run with --json for the details".to_string())
    })
}

/// At most this many rows of any one list are printed; `--json` has all.
const SHOWN_ROWS: usize = 8;

/// A scalar as plain text, or `None` for a nested object.
fn scalar(value: &JsonValue) -> Option<String> {
    match value {
        JsonValue::Str(s) => Some(s.clone()),
        JsonValue::Int(n) => Some(n.to_string()),
        JsonValue::Bool(b) => Some(b.to_string()),
        JsonValue::Null => Some("null".to_string()),
        JsonValue::Array(rows) => {
            let items: Vec<String> = rows.iter().filter_map(scalar).collect();
            Some(format!("[{}]", items.join(", ")))
        }
        _ => None,
    }
}

/// One row of a list as `key=value key=value`, or the scalar itself.
fn row_text(row: &JsonValue) -> String {
    match row.as_object() {
        Some(object) => object
            .iter()
            .filter_map(|(k, v)| scalar(v).map(|v| format!("{k}={v}")))
            .collect::<Vec<_>>()
            .join(" "),
        None => scalar(row).unwrap_or_default(),
    }
}

fn list_lines(label: &str, rows: &[JsonValue], out: &mut Vec<String>) {
    for row in rows.iter().take(SHOWN_ROWS) {
        out.push(format!("  {label}: {}", row_text(row)));
    }
    if rows.len() > SHOWN_ROWS {
        out.push(format!(
            "  ... and {} more (use --json for all {})",
            rows.len() - SHOWN_ROWS,
            rows.len()
        ));
    }
}

/// The facts a person needs in front of them when a verb refuses to go on
/// without `--yes` (or without a choice): what would be deleted, overwritten
/// or created, what looks unusual, the history to choose from, the paths a
/// take could not find. They are lines for stdout, the way a dry run prints
/// them; the refusal itself stays one line on stderr. Only these refusals
/// have any: an ordinary refusal is its message and a hint.
fn human_detail(code: &str, detail: &JsonObject) -> Vec<String> {
    let mut out = Vec::new();
    // restore-files prints its own, fuller rendering before it refuses.
    if code == "cli/no-confirmation" {
        return out;
    }
    if let Some(consequence) = detail.get("consequence").and_then(JsonValue::as_object) {
        if let Some(destructive) = consequence.get("destructive") {
            out.push(format!(
                "  destructive: {}",
                if destructive == &JsonValue::Bool(true) {
                    "yes"
                } else {
                    "no"
                }
            ));
        }
        if let Some(n) = consequence.get("taking").and_then(JsonValue::as_int) {
            out.push(format!("  taking {n} path(s)"));
        }
        if let Some(announcement) = consequence
            .get("announcement")
            .and_then(JsonValue::as_object)
        {
            for (key, label) in [
                ("targets", "delete"),
                ("overwrite", "overwrite"),
                ("create", "create"),
                ("mode_changes", "change the mode of"),
            ] {
                if let Some(rows) = announcement.get(key).and_then(JsonValue::as_array) {
                    let named: Vec<JsonValue> = rows
                        .iter()
                        .map(|row| {
                            let object = row.as_object();
                            let path = object.and_then(|o| o.get("path"));
                            match (
                                path.and_then(JsonValue::as_str),
                                object.and_then(|o| o.get("size")),
                            ) {
                                (Some(path), Some(JsonValue::Int(size))) => {
                                    JsonValue::from(format!("{path} ({size} bytes)"))
                                }
                                (Some(path), _) => JsonValue::from(path),
                                _ => row.clone(),
                            }
                        })
                        .collect();
                    list_lines(label, &named, &mut out);
                }
            }
            let rows = announcement.get("inert_by_boundary");
            let left_alone: Vec<(String, String)> = rows
                .and_then(JsonValue::as_array)
                .unwrap_or(&[])
                .iter()
                .filter_map(|row| {
                    let field = |key| row.as_object()?.get(key)?.as_str().map(str::to_string);
                    Some((field("path")?, field("reason")?))
                })
                .collect();
            out.extend(checkpoint_reconcile::announce::render_inert(&left_alone));
            let ignored = announcement.get("left_by_current_ignore");
            out.extend(
                checkpoint_reconcile::announce::render_left_by_current_ignore(
                    ignored.and_then(JsonValue::as_int).unwrap_or(0) as usize,
                ),
            );
        }
        if let Some(assessment) = consequence.get("assessment").and_then(JsonValue::as_object) {
            let unsaved = assessment.get("never_captured");
            if let Some(rows) = unsaved.and_then(JsonValue::as_array) {
                list_lines("in no checkpoint yet", rows, &mut out);
            }
            let reasons = assessment.get("reasons").and_then(JsonValue::as_array);
            for reason in reasons.unwrap_or(&[]) {
                if let Some(reason) = reason.as_object() {
                    let field = |k| reason.get(k).and_then(JsonValue::as_str).unwrap_or("");
                    out.push(format!("!! UNUSUAL {}: {}", field("code"), field("detail")));
                }
            }
        }
        return out;
    }
    if ["undo/", "redo/", "take/"]
        .iter()
        .any(|p| code.starts_with(p))
    {
        for (key, value) in detail.iter() {
            if key == "hint" || key == "recover" {
                continue;
            }
            match value {
                JsonValue::Array(rows) => list_lines(key, rows, &mut out),
                other => {
                    if let Some(text) = scalar(other) {
                        out.push(format!("  {key}: {text}"));
                    }
                }
            }
        }
    }
    out
}

fn write_text(
    report: &Report,
    stdout: Option<&mut dyn Write>,
    stderr: &mut impl Write,
    json: bool,
) {
    if let Some(stdout) = stdout {
        for line in human_detail(&report.code, &report.detail) {
            let _ = writeln!(stdout, "{line}");
        }
    }
    let _ = writeln!(stderr, "REFUSED [{}] {}", report.code, report.message);
    for notice in &report.loud_notices {
        let _ = writeln!(stderr, "{notice}");
    }
    if let Some(hint) = hint(report, json) {
        let _ = writeln!(stderr, "hint: {hint}");
    }
}

/// The `--json` refusal envelope. `document` is whatever the verb had already
/// printed (a plan, say) before it refused; it rides in `details.document`
/// so stdout stays one document.
fn envelope(report: &Report, document: Option<JsonValue>) -> JsonValue {
    let mut details = report.detail.clone();
    if let Some(document) = document {
        if details.get("document").is_none() {
            details.set("document", document);
        }
    }
    JsonValue::Object(JsonObject::from([
        ("ok", JsonValue::Bool(false)),
        ("code", JsonValue::from(report.code.as_str())),
        ("message", JsonValue::from(report.message.as_str())),
        ("exit", JsonValue::Int(i64::from(report.exit))),
        ("details", JsonValue::Object(details)),
    ]))
}

/// Report a refusal in plain-text mode: the refusal on stderr, and, for a
/// refusal that awaits a confirmation or a choice, its consequence on stdout.
pub fn report_text(err: &CliError, stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
    let report = describe(err);
    write_text(&report, Some(stdout), stderr, false);
    report.exit
}

/// Report a refusal in `--json` mode. `printed` is the stdout the verb had
/// buffered before it refused; it is never sent as such, only folded into the
/// envelope when it is itself one JSON document.
pub fn report_json(
    err: &CliError,
    printed: &[u8],
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    let report = describe(err);
    write_text(&report, None, stderr, true);
    let document = std::str::from_utf8(printed)
        .ok()
        .and_then(|text| parse_json(text).ok());
    let body = pretty(&envelope(&report, document))
        .unwrap_or_else(|_| format!("{{\"ok\":false,\"exit\":{}}}", report.exit));
    if writeln!(stdout, "{body}").is_err() {
        let _ = writeln!(stderr, "ckpt: could not write the refusal to stdout");
    }
    report.exit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn the_reclaim_safety_refusals_exit_as_verdicts_or_as_cannot_tell() {
        // "Could not find out": exit 3.
        for code in [
            "ws/cannot-tell",
            "ws/vcs-unknown",
            "ws/marker-unreadable",
            "ws/path-unreadable",
            "ws/policy-unreadable",
            "files/mount-table-unreadable",
        ] {
            assert_eq!(exit_code_for(code), 3, "{code}");
        }
        // A verdict about what is there: exit 1.
        for code in [
            "ws/nested-vcs-ignored",
            "ws/hidden-changes-ignored",
            "ws/modified-tracked-ignored",
            "ws/untracked-ignored",
            "ws/aside-entry",
            "ws/nested-mount",
            "ws/nested-subvolume",
            "ws/tree-is-mount",
            "ws/mount-guard-unavailable",
            "ws/changed-after-verify",
            "ws/reclaim-damaged",
            "ws/rescue-unverified",
            "fs/mount-boundary",
            "restore/unlink-failed",
        ] {
            assert_eq!(exit_code_for(code), 1, "{code}");
        }
    }

    #[test]
    fn exit_codes_follow_the_documented_table() {
        for code in USAGE_CODES {
            assert_eq!(exit_code_for(code), 2, "{code}");
        }
        assert_eq!(exit_code_for("ws/cannot-tell"), 3);
        assert_eq!(exit_code_for("lock/timeout"), 4);
        for code in ["head/missing", "cli/no-project", "ws/reclaim-needs-yes", ""] {
            assert_eq!(exit_code_for(code), 1, "{code}");
        }
    }

    #[test]
    fn json_is_requested_the_way_parse_args_reads_it() {
        assert!(json_requested(&argv(&["log", "--json"])));
        assert!(json_requested(&argv(&["--json", "log"])));
        assert!(!json_requested(&argv(&["log", "--json=1"])));
        assert!(!json_requested(&argv(&["log"])));
        assert!(!json_requested(&argv(&["log", "--json="])));
        assert!(json_requested(&argv(&["log", "--json", "--json="])));
        assert!(json_requested(&argv(&["log", "--json=", "--json"])));
        // Operand text after a bare `--` is never a flag.
        assert!(!json_requested(&argv(&["take", "c1", "--", "--json"])));
        // Even when the arguments themselves are the problem.
        assert!(json_requested(&argv(&["log", "--limit", "--json"])));
    }
}
