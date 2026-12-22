//! The default text of `ckpt log`: one readable line per checkpoint.
//!
//! ```text
//! 3fa9c1d2  3h ago    1 file changed        (main)  before the refactor
//! 9be01c44  2d ago    first save, 3 files           add the readme
//! ```
//!
//! short id, age, how many files that save changed against its parent, the
//! heads that name it (safety heads are not listed), and the message given
//! to `ckpt save -m`. `--json` is untouched apart from a `message` key on
//! entries that have one.

use std::collections::HashMap;

use checkpoint_format::{canonicalize, parse_iso_ms_utc, JsonValue, RecordId};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::StoreReader;

use crate::render::{log_footer, one_line};

/// Reading two manifests per line is the cost of "files changed". Beyond this
/// many lines the column says `-` instead of making a long log slow.
const FILE_COUNTS_FOR: usize = 100;

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// "just now", "42s ago", "5m ago", "3h ago", "12d ago".
pub(crate) fn age(ts: Option<&str>, now_ms: f64) -> String {
    let Some(at) = ts.and_then(parse_iso_ms_utc) else {
        return "?".to_string();
    };
    let seconds = ((now_ms - at as f64) / 1000.0).floor();
    if !seconds.is_finite() || seconds < 5.0 {
        return "just now".to_string();
    }
    let seconds = seconds as u64;
    match seconds {
        0..=59 => format!("{seconds}s ago"),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=172_799 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

/// Path → entry, for comparing two saves.
type Files = HashMap<String, JsonValue>;

/// The files of a save. `None` when the record or its files lane cannot be
/// read.
fn files_of(store: &StoreReader, id: &str) -> Option<Files> {
    let record_id = RecordId::new(id).ok()?;
    let entry = store.records.read_if_present(&record_id).ok()?;
    let payload = read_manifest(&store.blobs, &store.registry, &entry.record?, FILES_LANE).ok()?;
    let JsonValue::Array(rows) = payload.into_object()?.remove("entries")? else {
        return None;
    };
    rows.into_iter()
        .map(|row| Some((field(&row, "path")?.as_str()?.to_string(), row)))
        .collect()
}

/// How many paths two saves do not have in common, or not alike.
fn files_changed(before: &Files, now: &Files) -> usize {
    // Two rows are equal by their canonical JSON; rows of one writer are
    // equal as they stand, so that is only asked of the few that are not.
    let alike = |a: &JsonValue, b: &JsonValue| {
        a == b || matches!((canonicalize(a), canonicalize(b)), (Ok(a), Ok(b)) if a == b)
    };
    let kept = |(path, row): &(&String, &JsonValue)| {
        before.get(*path).is_some_and(|before| alike(before, row))
    };
    now.iter().filter(|entry| !kept(entry)).count()
        + before
            .keys()
            .filter(|path| !now.contains_key(*path))
            .count()
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Names of the heads that point at each checkpoint (safety heads left out).
fn heads_by_checkpoint(store: &StoreReader) -> HashMap<String, Vec<String>> {
    let mut by_id: HashMap<String, Vec<String>> = HashMap::new();
    for head in store.heads.list().unwrap_or_default() {
        if field(&head, "rescue") == Some(&JsonValue::Bool(true)) {
            continue;
        }
        if let (Some(name), Some(id)) = (
            field(&head, "name").and_then(JsonValue::as_str),
            field(&head, "checkpoint_id").and_then(JsonValue::as_str),
        ) {
            by_id
                .entry(id.to_string())
                .or_default()
                .push(name.to_string());
        }
    }
    for names in by_id.values_mut() {
        names.sort();
    }
    by_id
}

pub(crate) fn log_lines(store: &StoreReader, result: &JsonValue, now_ms: f64) -> Vec<String> {
    let heads = heads_by_checkpoint(store);
    // The files of the last parent read: the next line is that parent. Older
    // ones are let go, a long log of a large tree does not fit in memory.
    let mut known: Option<(String, Option<Files>)> = None;
    let entries = field(result, "entries")
        .and_then(JsonValue::as_array)
        .unwrap_or(&[]);
    let mut lines = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let id = field(entry, "id").and_then(JsonValue::as_str).unwrap_or("");
        let short = field(entry, "short_serial")
            .and_then(JsonValue::as_str)
            .unwrap_or_else(|| id.get(..8).unwrap_or(id));
        let state = field(entry, "state").and_then(JsonValue::as_str);
        if state == Some("damaged") {
            lines.push(format!(
                "{}  DAMAGED ({})",
                id.get(..8).unwrap_or(id),
                field(entry, "code")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("unreadable")
            ));
            continue;
        }
        if state != Some("present") {
            lines.push(format!(
                "{}  PRUNED (bytes collected by retention)",
                id.get(..8).unwrap_or(id)
            ));
            continue;
        }
        let parent = field(entry, "parents")
            .and_then(JsonValue::as_array)
            .and_then(|parents| parents.first())
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        let files = if index >= FILE_COUNTS_FOR {
            "-".to_string()
        } else {
            let now = match known.take() {
                Some((known_id, files)) if known_id == id => files,
                _ => files_of(store, id),
            };
            match (now, parent) {
                (None, _) => "files unknown".to_string(),
                (Some(now), None) => format!("first save, {}", plural(now.len(), "file")),
                (Some(now), Some(parent)) => {
                    let before = files_of(store, &parent);
                    let changed = before.as_ref().map(|before| files_changed(before, &now));
                    known = Some((parent, before));
                    match changed {
                        None => "files unknown".to_string(),
                        Some(0) => "no files changed".to_string(),
                        Some(changed) => format!("{} changed", plural(changed, "file")),
                    }
                }
            }
        };
        let names = heads
            .get(id)
            .map(|names| format!("({})  ", names.join(", ")))
            .unwrap_or_default();
        let message = field(entry, "message")
            .and_then(JsonValue::as_str)
            .map(one_line)
            .unwrap_or_default();
        let ts = field(entry, "ts").and_then(JsonValue::as_str);
        lines.push(
            format!(
                "{short}  {:<8}  {files:<21}  {names}{message}",
                age(ts, now_ms)
            )
            .trim_end()
            .to_string(),
        );
    }
    lines.extend(log_footer(result));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_like_a_person_would_say_them() {
        let at = parse_iso_ms_utc("2026-10-21T00:00:00.000Z").unwrap() as f64;
        let ago = |ms: f64| age(Some("2026-10-21T00:00:00.000Z"), at + ms);
        assert_eq!(ago(0.0), "just now");
        assert_eq!(ago(4_000.0), "just now");
        assert_eq!(ago(42_000.0), "42s ago");
        assert_eq!(ago(5.0 * 60_000.0), "5m ago");
        assert_eq!(ago(3.0 * 3_600_000.0), "3h ago");
        assert_eq!(ago(47.0 * 3_600_000.0), "47h ago");
        assert_eq!(ago(12.0 * 86_400_000.0), "12d ago");
        // A clock behind the record is not "negative time".
        assert_eq!(ago(-1_000_000.0), "just now");
        assert_eq!(age(None, at), "?");
        assert_eq!(age(Some("not a date"), at), "?");
        assert_eq!(ago(f64::NAN), "just now");
    }
}
