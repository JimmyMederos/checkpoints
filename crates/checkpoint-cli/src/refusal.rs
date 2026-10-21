//! How a refusal leaves the process, for people and for machines.
//!
//! One typed refusal, three renderings of the same facts:
//!
//! - **exit code** ([`exit_code_for`]): the single place a refusal code
//!   becomes a process status. `1` refused, `2` usage error, `3` cannot tell,
//!   `4` store busy (reserved for the lock-timeout refusal; it maps here when
//!   that code lands). `0` is success and never comes from here.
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
const USAGE_CODES: [&str; 4] = [
    "cli/usage",
    "cli/flag-missing-value",
    "cli/unknown-flag",
    "cli/unknown-command",
];

/// The process exit status for a refusal code. `1` unless the code names a
/// usage error (2) or an honest "cannot tell" (3).
pub fn exit_code_for(code: &str) -> i32 {
    if USAGE_CODES.contains(&code) {
        2
    } else if code == "ws/cannot-tell" {
        3
    } else {
        1
    }
}

/// Did the caller ask for `--json`? Decided from the raw arguments, so it
/// also holds when the arguments themselves are what failed to parse. Mirrors
/// `parse_args`: stops at a bare `--`, the last `--json` wins, and an empty
/// inline value (`--json=`) is false.
pub fn json_requested(argv: &[String]) -> bool {
    let mut json = false;
    for token in argv {
        if token == "--" {
            break;
        }
        if token == "--json" {
            json = true;
        } else if let Some(value) = token.strip_prefix("--json=") {
            json = !value.is_empty();
        }
    }
    json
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
/// text does not carry, where to get it.
fn hint(report: &Report) -> Option<String> {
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
        (!report.detail.is_empty()).then(|| "re-run with --json for the details".to_string())
    })
}

fn write_text(report: &Report, stderr: &mut impl Write) {
    let _ = writeln!(stderr, "REFUSED [{}] {}", report.code, report.message);
    for notice in &report.loud_notices {
        let _ = writeln!(stderr, "{notice}");
    }
    if let Some(hint) = hint(report) {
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

/// Report a refusal in plain-text mode: stderr only.
pub fn report_text(err: &CliError, stderr: &mut impl Write) -> i32 {
    let report = describe(err);
    write_text(&report, stderr);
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
    write_text(&report, stderr);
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
    fn exit_codes_follow_the_documented_table() {
        for code in USAGE_CODES {
            assert_eq!(exit_code_for(code), 2, "{code}");
        }
        assert_eq!(exit_code_for("ws/cannot-tell"), 3);
        for code in ["head/missing", "cli/no-project", "ws/reclaim-needs-yes", ""] {
            assert_eq!(exit_code_for(code), 1, "{code}");
        }
    }

    #[test]
    fn json_is_requested_the_way_parse_args_reads_it() {
        assert!(json_requested(&argv(&["log", "--json"])));
        assert!(json_requested(&argv(&["--json", "log"])));
        assert!(json_requested(&argv(&["log", "--json=1"])));
        assert!(!json_requested(&argv(&["log"])));
        assert!(!json_requested(&argv(&["log", "--json="])));
        assert!(!json_requested(&argv(&["log", "--json", "--json="])));
        assert!(json_requested(&argv(&["log", "--json=", "--json"])));
        // Operand text after a bare `--` is never a flag.
        assert!(!json_requested(&argv(&["take", "c1", "--", "--json"])));
        // Even when the arguments themselves are the problem.
        assert!(json_requested(&argv(&["log", "--limit", "--json"])));
    }
}
