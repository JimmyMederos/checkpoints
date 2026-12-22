//! The output surface: the `JSON.stringify(value, null, 2)` pretty printer,
//! `summarizeDetail`, `emit`, and the CLI's `bytes()` — every terminal line
//! and every machine byte derives here so text and `--json` cannot drift.

use std::borrow::Cow;
use std::io::{self, Write};

use checkpoint_format::canonical::stringify_json;
use checkpoint_format::error::CheckpointError;
use checkpoint_format::parse::js_number_to_string;
use checkpoint_format::{JsonObject, JsonValue};

use crate::args::ParsedArgs;

/// Once a reader goes away, discard further writes to that stream. Preserve
/// the command's own exit status and all other output errors.
pub(crate) struct Output<W> {
    writer: W,
    closed: bool,
}

impl<W: Write> Output<W> {
    pub(crate) fn new(writer: W) -> Self {
        Self {
            writer,
            closed: false,
        }
    }

    fn write_or_discard<T>(
        &mut self,
        discarded: T,
        write: impl FnOnce(&mut W) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.closed {
            return Ok(discarded);
        }
        match write(&mut self.writer) {
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                self.closed = true;
                Ok(discarded)
            }
            other => other,
        }
    }
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_or_discard(bytes.len(), |writer| writer.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.write_or_discard((), Write::flush)
    }
}

/// Best-effort diagnostic from a provider callback or a subprocess route.
pub(crate) fn diagnostic(args: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{args}");
}

/// `JSON.stringify(value, null, 2)` exactly: empty `{}`/`[]` inline, a
/// `": "` key separator, two-space indent, string leaves through the one
/// stringifier (`checkpoint_format::stringify_json`).
pub fn pretty(value: &JsonValue) -> Result<String, CheckpointError> {
    let mut out = String::new();
    write_pretty(value, 0, &mut out)?;
    Ok(out)
}

fn write_pretty(value: &JsonValue, indent: usize, out: &mut String) -> Result<(), CheckpointError> {
    let pad = |depth: usize| "  ".repeat(depth);
    match value {
        JsonValue::Object(object) if object.is_empty() => out.push_str("{}"),
        JsonValue::Object(object) => {
            out.push('{');
            let mut first = true;
            for (key, entry) in object.iter() {
                if first {
                    first = false;
                } else {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&pad(indent + 1));
                out.push_str(&stringify_json(&JsonValue::from(key))?);
                out.push_str(": ");
                write_pretty(entry, indent + 1, out)?;
            }
            out.push('\n');
            out.push_str(&pad(indent));
            out.push('}');
        }
        JsonValue::Array(entries) if entries.is_empty() => out.push_str("[]"),
        JsonValue::Array(entries) => {
            out.push('[');
            for (index, entry) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&pad(indent + 1));
                write_pretty(entry, indent + 1, out)?;
            }
            out.push('\n');
            out.push_str(&pad(indent));
            out.push(']');
        }
        JsonValue::ApiNumber(number) => {
            out.push_str(&js_number_to_string(number.get()));
        }
        leaf => out.push_str(&stringify_json(leaf)?),
    }
    Ok(())
}

/// A refusal must be readable. Listing 85 affected entries in full is the
/// API's job (and --json still carries every one); a terminal gets the count
/// and the first few, so the REASON is not buried under its own evidence.
pub const DETAIL_SAMPLE: usize = 8;

/// `summarizeDetail(detail)` — long arrays are truncated to DETAIL_SAMPLE
/// rows plus a named remainder.
pub fn summarize_detail(detail: &JsonObject) -> JsonObject {
    let mut out = JsonObject::new();
    for (key, value) in detail.iter() {
        if let JsonValue::Array(entries) = value {
            if entries.len() > DETAIL_SAMPLE {
                let mut kept: Vec<JsonValue> = entries[..DETAIL_SAMPLE].to_vec();
                kept.push(JsonValue::from(format!(
                    "... and {} more (use --json for all {})",
                    entries.len() - DETAIL_SAMPLE,
                    entries.len()
                )));
                out.set(key, JsonValue::Array(kept));
                continue;
            }
        }
        out.set(key, value.clone());
    }
    out
}

/// `bytes(count)` from the CLI — B/KiB/MiB/GiB/TiB, one decimal past the
/// first unit, non-finite rendered "?".
pub fn bytes(count: f64) -> String {
    if !count.is_finite() {
        return "?".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = count;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        // `${value}` — the plain integer spelling.
        js_number_to_string(value) + " B"
    } else {
        let rounded = (value * 10.0).round() / 10.0;
        format!("{rounded:.1} {}", UNITS[unit])
    }
}

/// `emit(flags, payload, lines)`: `--json` writes the pretty payload and
/// nothing else; text mode writes the lines, then any payload notices not
/// already said by a line.
pub fn emit(
    flags: &ParsedArgs,
    payload: &JsonValue,
    lines: &[String],
    stdout: &mut impl Write,
) -> Result<(), CheckpointError> {
    emit_with_notice_text(flags, payload, lines, stdout, |message| {
        Cow::Borrowed(message)
    })
}

pub(crate) fn emit_with_notice_text(
    flags: &ParsedArgs,
    payload: &JsonValue,
    lines: &[String],
    stdout: &mut impl Write,
    notice_text: fn(&str) -> Cow<'_, str>,
) -> Result<(), CheckpointError> {
    // A verb that changes a store the person did not name says which one.
    let store = crate::store::announced_store(flags);
    let named_payload = match (&store, payload) {
        (Some(store), JsonValue::Object(object)) => {
            let mut object = object.clone();
            object.set("store", JsonValue::from(store.display().to_string()));
            Some(JsonValue::Object(object))
        }
        _ => None,
    };
    let payload = named_payload.as_ref().unwrap_or(payload);
    if flags.flag_bool("json") {
        writeln!(stdout, "{}", pretty(payload)?).map_err(io_error)?;
        return Ok(());
    }
    for line in lines {
        writeln!(stdout, "{line}").map_err(io_error)?;
    }
    if let Some(store) = &store {
        writeln!(stdout, "store: {}", store.display()).map_err(io_error)?;
    }
    let notices = payload
        .as_object()
        .and_then(|p| p.get("notices"))
        .and_then(JsonValue::as_array);
    if let Some(notices) = notices {
        // MUTANT:notices-not-printed
        for notice in notices {
            let message = notice
                .as_object()
                .and_then(|n| n.get("message"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let message = notice_text(message);
            if lines.iter().any(|line| line.contains(message.as_ref())) {
                continue;
            }
            let loud = notice
                .as_object()
                .and_then(|n| n.get("level"))
                .and_then(JsonValue::as_str)
                == Some("loud");
            writeln!(stdout, "{} {message}", if loud { "!!" } else { "--" }).map_err(io_error)?;
        }
    }
    Ok(())
}

/// `notices` in a payload that has the key only when there are any; [`emit`]
/// prints them.
pub(crate) fn set_notices(payload: &mut JsonObject, notices: &[JsonObject]) {
    if !notices.is_empty() {
        let rows = notices.iter().cloned().map(JsonValue::Object).collect();
        payload.set("notices", JsonValue::Array(rows));
    }
}

fn io_error(err: std::io::Error) -> CheckpointError {
    CheckpointError::io(err, "writing to stdout failed", JsonObject::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::parse_args;

    fn parsed(argv: &[&str]) -> ParsedArgs {
        parse_args(&argv.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn pretty_matches_json_stringify_two_space() {
        let value = JsonValue::Object(JsonObject::from([
            ("b", JsonValue::Int(1)),
            ("a", JsonValue::Array(vec![])),
            ("o", JsonValue::Object(JsonObject::new())),
            (
                "nested",
                JsonValue::Object(JsonObject::from([("s", JsonValue::from("x\"y\n"))])),
            ),
        ]));
        assert_eq!(
            pretty(&value).unwrap(),
            "{\n  \"b\": 1,\n  \"a\": [],\n  \"o\": {},\n  \"nested\": {\n    \"s\": \"x\\\"y\\n\"\n  }\n}"
        );
    }

    #[test]
    fn summarize_detail_names_the_remainder() {
        let detail = JsonObject::from([(
            "affected",
            JsonValue::Array((0..10).map(JsonValue::Int).collect()),
        )]);
        let summarized = summarize_detail(&detail);
        let rows = summarized
            .get("affected")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert_eq!(rows.len(), DETAIL_SAMPLE + 1);
        assert_eq!(
            rows[DETAIL_SAMPLE],
            JsonValue::from("... and 2 more (use --json for all 10)")
        );
    }

    #[test]
    fn bytes_ladder_matches_the_js() {
        assert_eq!(bytes(f64::NAN), "?");
        assert_eq!(bytes(0.0), "0 B");
        assert_eq!(bytes(512.0), "512 B");
        assert_eq!(bytes(1024.0), "1.0 KiB");
        assert_eq!(bytes(11.8 * 1024.0 * 1024.0 * 1024.0), "11.8 GiB");
    }

    #[test]
    fn json_emit_is_pretty_plus_newline() {
        let mut out: Vec<u8> = Vec::new();
        emit(
            &parsed(&["log", "--json"]),
            &JsonValue::Object(JsonObject::from([("x", JsonValue::Int(1))])),
            &["ignored in json mode".to_string()],
            &mut out,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "{\n  \"x\": 1\n}\n");
    }

    #[test]
    fn text_emit_prints_notices_the_lines_did_not_say() {
        let payload = JsonValue::Object(JsonObject::from([(
            "notices",
            JsonValue::Array(vec![
                JsonValue::Object(JsonObject::from([
                    ("level", JsonValue::from("loud")),
                    ("message", JsonValue::from("already said")),
                ])),
                JsonValue::Object(JsonObject::from([
                    ("level", JsonValue::from("notice")),
                    ("message", JsonValue::from("fresh fact")),
                ])),
            ]),
        )]));
        let mut out: Vec<u8> = Vec::new();
        emit(
            &parsed(&["save"]),
            &payload,
            &["this line says: already said".to_string()],
            &mut out,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "this line says: already said\n-- fresh fact\n"
        );
    }
}
