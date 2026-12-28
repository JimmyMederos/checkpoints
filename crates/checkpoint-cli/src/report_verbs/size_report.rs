use std::io::Write;
use std::path::PathBuf;

use checkpoint_capture::{size_report, SizeReport, SizeReportRequest};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::{lexical_resolve, PlatformRootedDir};

use crate::args::{js_number, ParsedArgs};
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
        let width = row.path.encode_utf16().count();
        let padded = format!("{}{}", row.path, " ".repeat(28_usize.saturating_sub(width)));
        format!(
            "  {} {:>10}  {} files",
            padded,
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
        lines.extend(report.suggestions.iter().map(|row| {
            format!(
                "  {:<20}{:>10}  {}",
                row.pattern,
                bytes(row.bytes.get()),
                row.reason
            )
        }));
        lines.push(format!(
            "Only add paths to {} if you can recreate all their files. Its rules replace automatic detection and can exclude tracked source.",
            report.ignore_file
        ));
    } else if report.total_files.get() > 0.0 {
        lines.push(String::new());
        lines.push(format!(
            "Nothing here looks like build output, so no lines are suggested for {}.",
            report.ignore_file
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use crate::args::js_number;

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
        assert_eq!(js_number("1e400"), f64::INFINITY);
        assert_eq!(js_number("\u{feff}2\u{feff}"), 2.0);
        assert!(js_number("\u{0085}2\u{0085}").is_nan());
        assert!(js_number("\u{001c}2\u{001c}").is_nan());
        assert_eq!(js_number("0x20000000000001"), 9_007_199_254_740_992.0);
        assert_eq!(js_number(&format!("0x1{}", "0".repeat(256))), f64::INFINITY);
    }
}
