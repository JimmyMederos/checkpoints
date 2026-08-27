use checkpoint_format::value::JsonValue;

use super::special::compare_thrown;
use super::structural::{first_mismatch, mismatches, snippet};
use super::Verdict;

pub(super) fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

pub(super) static NULL: JsonValue = JsonValue::Null;

/// `value[key]` with a null default (the JS `obj[key] ?? null` reading).
pub(super) fn at<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    field(value, key).unwrap_or(&NULL)
}

pub(super) fn field_str<'a>(value: &'a JsonValue, key: &str) -> Option<&'a str> {
    field(value, key).and_then(JsonValue::as_str)
}

/// `records`: row-wise, with `{id, error}` rows compared under the refusal
/// rule and full-record rows structurally.
pub(super) fn compare_records(expected: &JsonValue, actual: &JsonValue) -> Verdict {
    let (Some(expected_rows), Some(actual_rows)) = (expected.as_array(), actual.as_array()) else {
        return Verdict::Failed(format!(
            "records: expected an array, got {}",
            snippet(actual)
        ));
    };
    if expected_rows.len() != actual_rows.len() {
        return Verdict::Failed(format!(
            "records: array length expected {} got {}",
            expected_rows.len(),
            actual_rows.len()
        ));
    }
    let mut accepted: Vec<String> = Vec::new();
    for (index, (expected_row, actual_row)) in
        expected_rows.iter().zip(actual_rows.iter()).enumerate()
    {
        let path = format!("records[{index}]");
        match field(expected_row, "error") {
            Some(expected_error) => {
                if let Some(found) = first_mismatch(
                    at(expected_row, "id"),
                    at(actual_row, "id"),
                    &format!("{path}.id"),
                ) {
                    return Verdict::Failed(found);
                }
                let Some(actual_error) = field(actual_row, "error") else {
                    return Verdict::Failed(format!(
                        "{path}: expected a read refusal, Rust read the record fine"
                    ));
                };
                match compare_thrown(expected_error, actual_error, &format!("{path}.error")) {
                    Verdict::Green(evidence) => {
                        if evidence.starts_with("refusal accepted") {
                            accepted.push(format!("row {index}: {evidence}"));
                        }
                    }
                    other => return other,
                }
            }
            None => {
                if field(actual_row, "error").is_some() {
                    return Verdict::Failed(format!(
                        "{path}: Rust refused a record the JS engine read fine"
                    ));
                }
                if let Some(found) = first_mismatch(expected_row, actual_row, &path) {
                    return Verdict::Failed(found);
                }
            }
        }
    }
    if accepted.is_empty() {
        Verdict::Green(format!(
            "{} record row(s) structurally equal",
            expected_rows.len()
        ))
    } else {
        Verdict::Green(format!(
            "{} record row(s); {}",
            expected_rows.len(),
            accepted.join("; ")
        ))
    }
}

/// `verify` / `verify_without_key`: full structural comparison, with ONE
/// classified exception. A torn record's finding `detail` carries raw V8
/// parser text on the JS side (`Unterminated string in JSON at position …`)
/// and the typed `json/malformed` wording on the Rust side — non-contractual
/// per VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4 (verdicts, codes and counts are
/// identical; message text is not). The acceptance is deliberately narrow:
/// the expected text must carry the V8 `" in JSON at position "` signature
/// AND the Rust text must carry the typed `json/` code, and both are
/// recorded in the evidence, so the exception cannot silently widen.
///
/// CL-1 reality (VALID-V1-STORE §7.1/§9): the committed `verify_without_key`
/// expected doc ALREADY answers `cannot-tell` for the keyless sealed store
/// (the no-key-supplied branch), and this port answers the same, so the row
/// compares exactly. The classified correction concerns the WRONG-key case —
/// the frozen JS's dead `env/unknown-key[-version]` check turns
/// `env/key-missing` into DAMAGED where doctrine says cannot-tell — which no
/// corpus fixture exercises; if a regenerated corpus ever flips this
/// expected doc to the defective JS answer, THIS ROW MUST GO RED.
pub(super) fn compare_verify(expected: &JsonValue, actual: &JsonValue, key: &str) -> Verdict {
    let cl1_note = "CL-1 (VALID-V1-STORE §7.1/§9): keyless sealed store answers cannot-tell on both sides; \
                    the classified JS defect (wrong-key → damaged via the dead env/unknown-key branch) is \
                    not exercised by this corpus and a regenerated expected doc saying `damaged` here must fail this row";
    let mut found = Vec::new();
    mismatches(expected, actual, key, &mut found);
    let mut accepted: Vec<String> = Vec::new();
    for mismatch in found {
        let is_finding_detail = mismatch
            .path
            .strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(".findings["))
            .is_some_and(|rest| rest.ends_with("].detail"));
        let acceptable = is_finding_detail
            && matches!((&mismatch.expected, &mismatch.actual), (JsonValue::Str(e), JsonValue::Str(a))
                if e.contains(" in JSON at position ") && a.contains("json/"));
        if acceptable {
            accepted.push(format!(
                "{}: js={} rust={}",
                mismatch.path,
                snippet(&mismatch.expected),
                snippet(&mismatch.actual)
            ));
        } else {
            return Verdict::Failed(format!(
                "{}: expected {} got {}",
                mismatch.path,
                snippet(&mismatch.expected),
                snippet(&mismatch.actual)
            ));
        }
    }
    let mut evidence = if accepted.is_empty() {
        "structural match (object key order ignored)".to_string()
    } else {
        format!(
            "finding detail carries raw V8 parser text on the JS side (non-contractual, VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4); accepted: {}",
            accepted.join("; ")
        )
    };
    if key == "verify_without_key" {
        evidence = format!("{evidence}; {cl1_note}");
    }
    Verdict::Green(evidence)
}

/// A head-name-keyed map out of a list answer's rows (CL-9: order is never
/// asserted).
fn by_name(rows: &JsonValue, path: &str) -> Result<Vec<(String, JsonValue)>, Verdict> {
    let Some(array) = rows.as_array() else {
        return Err(Verdict::Failed(format!(
            "{path}: expected an array, got {}",
            snippet(rows)
        )));
    };
    let mut out = Vec::new();
    for row in array {
        let name = field_str(row, "name").unwrap_or("").to_string();
        out.push((name, row.clone()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Compare two name-keyed row sets (used by `heads.list` and
/// `list_heads.heads`).
pub(super) fn compare_named_rows(
    expected: &JsonValue,
    actual: &JsonValue,
    path: &str,
) -> Result<usize, Verdict> {
    let expected_rows = by_name(expected, path)?;
    let actual_rows = by_name(actual, path)?;
    let expected_names: Vec<&str> = expected_rows.iter().map(|(n, _)| n.as_str()).collect();
    let actual_names: Vec<&str> = actual_rows.iter().map(|(n, _)| n.as_str()).collect();
    if expected_names != actual_names {
        return Err(Verdict::Failed(format!(
            "{path}: head names expected [{}] got [{}]",
            expected_names.join(", "),
            actual_names.join(", ")
        )));
    }
    for ((name, expected_row), (_, actual_row)) in expected_rows.iter().zip(actual_rows.iter()) {
        if let Some(found) = first_mismatch(expected_row, actual_row, &format!("{path}[{name}]")) {
            return Err(Verdict::Failed(found));
        }
    }
    Ok(expected_rows.len())
}
