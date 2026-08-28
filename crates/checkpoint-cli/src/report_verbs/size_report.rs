use std::io::Write;
use std::path::PathBuf;

use checkpoint_capture::{size_report, SizeReport, SizeReportRequest};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::{lexical_resolve, PlatformRootedDir};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store_root, CliError};

pub(crate) fn cmd_size_report(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let root = resolve_path(parsed.flag("root"))?;
    let store_root = resolve_store_root(parsed)?;
    let authority = PlatformRootedDir::open(&root)?;
    let report = size_report(
        &root,
        &authority,
        SizeReportRequest {
            store_root: Some(store_root),
            limit: parsed.flag("limit").map_or(10.0, js_number),
            ..SizeReportRequest::default()
        },
    )?;
    let payload = report_json(&report);
    let lines = report_lines(&report, &root);
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}

fn resolve_path(raw: Option<&str>) -> std::io::Result<PathBuf> {
    let path = raw.map_or_else(PathBuf::new, PathBuf::from);
    let joined = if path.as_os_str().is_empty() {
        std::env::current_dir()?
    } else if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(lexical_resolve(&joined))
}

fn js_number(raw: &str) -> f64 {
    let value = raw.trim();
    if value.is_empty() {
        return 0.0;
    }
    match value {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let radix = [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ];
    for (prefix, base) in radix {
        if let Some(digits) = value.strip_prefix(prefix) {
            return u64::from_str_radix(digits, base).map_or(f64::NAN, |number| number as f64);
        }
    }
    match value.parse::<f64>() {
        Ok(number) if number.is_finite() || number.is_nan() => number,
        _ => f64::NAN,
    }
}

fn report_json(report: &SizeReport) -> JsonValue {
    let directories = report
        .directories
        .iter()
        .map(|row| {
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(row.path.as_str())),
                ("bytes", JsonValue::ApiNumber(row.bytes)),
                ("files", JsonValue::ApiNumber(row.files)),
            ]))
        })
        .collect();
    let suggestions = report
        .suggestions
        .iter()
        .map(|row| {
            JsonValue::Object(JsonObject::from([
                ("pattern", JsonValue::from(row.pattern.as_str())),
                ("bytes", JsonValue::ApiNumber(row.bytes)),
                ("files", JsonValue::ApiNumber(row.files)),
                ("reason", JsonValue::from(row.reason)),
            ]))
        })
        .collect();
    JsonValue::Object(JsonObject::from([
        ("root_id", JsonValue::from(report.root_id.as_str())),
        ("total_bytes", JsonValue::ApiNumber(report.total_bytes)),
        ("total_files", JsonValue::ApiNumber(report.total_files)),
        ("directories", JsonValue::Array(directories)),
        ("suggestions", JsonValue::Array(suggestions)),
        ("ignore_file", JsonValue::from(report.ignore_file)),
        ("applied", JsonValue::Bool(report.applied)),
    ]))
}

fn report_lines(report: &SizeReport, root: &std::path::Path) -> Vec<String> {
    let mut lines = vec![format!(
        "{} files, {} in {}",
        checkpoint_format::parse::js_number_to_string(report.total_files.get()),
        bytes(report.total_bytes.get()),
        root.display()
    )];
    lines.extend(report.directories.iter().map(|row| {
        format!(
            "  {:<28} {:>10}  {} files",
            row.path,
            bytes(row.bytes.get()),
            checkpoint_format::parse::js_number_to_string(row.files.get())
        )
    }));
    if !report.suggestions.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "Candidates for {} — NOT applied, nothing was written:",
            report.ignore_file
        ));
        lines.extend(
            report
                .suggestions
                .iter()
                .map(|row| format!("  {}", row.pattern)),
        );
        lines.push(format!(
            "Add the ones you do not want checkpointed to {} yourself.",
            report.ignore_file
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::js_number;

    #[test]
    fn limit_number_coercion_matches_javascript_inputs() {
        assert_eq!(js_number(" 2.9 "), 2.9);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("0b10"), 2.0);
        assert_eq!(js_number("0o10"), 8.0);
        assert!(js_number("not-a-number").is_nan());
        assert!(js_number("inf").is_nan());
        assert_eq!(js_number("Infinity"), f64::INFINITY);
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
    }
}
