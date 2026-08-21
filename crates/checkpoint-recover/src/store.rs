//! Store-side reads for the recovery tool, derived from `recover.mjs` and
//! the frozen store bytes — independently of `checkpoint-salvage`'s readers
//! (audit correction 7: the record layout, manifest shape, and ref
//! resolution here are ported from the script, not shared with the engine
//! port).
//!
//! On-disk contract (from `recover.mjs:14-17`):
//!   `<store>/records/<2>/<id>.json`   a JSON record naming its lanes
//!   `<store>/objects/<2>/<sha256>`    a blob, named by the sha256 of its
//!                                     bytes
//!
//! Like the script, these reads are plain joins under the operator-supplied
//! `--store` with no containment gate: the script's trust posture is "the
//! store is mine", and this port keeps it (the containment correction is
//! scoped to manifest entry paths under `--out`, the attacker-influenced
//! side — see `recover.rs`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use checkpoint_format::{parse_json_bytes, sha256_hex, JsonObject, JsonValue};

use crate::{slice12, RecoverError};

/// One discovered record row, mirroring the `{id, ts, lanes, record}` shape
/// `recover.mjs:listRecords` pushes.
#[derive(Debug, Clone)]
pub struct RecordRow {
    pub id: String,
    /// `record.ts`, kept as a JSON value for `String(ts)` rendering. `None`
    /// = the key is ABSENT (JS `undefined`); JSON `null` stays
    /// `Some(JsonValue::Null)` — the two render differently (`"undefined"`
    /// vs `"null"`) and `??` treats both as missing.
    pub ts: Option<JsonValue>,
    /// `Object.keys(record.lanes ?? {})`.
    pub lanes: Vec<String>,
    pub record: JsonObject,
}

/// `String(value)` for the JSON value model — the rendering the script's
/// template literals and sort key rely on.
///
/// `Array` joins its elements' renderings with `,` and `Object` renders
/// `[object Object]`: JS `String()` does exactly that (with `null` inside an
/// array rendering as the empty string — a fidelity this model does not
/// need, since minted `ts` values are ISO strings; non-contractual edge).
pub fn js_display(value: Option<&JsonValue>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(JsonValue::Null) => "null".to_string(),
        Some(JsonValue::Bool(b)) => b.to_string(),
        Some(JsonValue::Int(n)) => n.to_string(),
        Some(JsonValue::Str(s)) => s.clone(),
        Some(JsonValue::Array(entries)) => entries
            .iter()
            .map(|entry| js_display(Some(entry)))
            .collect::<Vec<_>>()
            .join(","),
        Some(JsonValue::Object(_)) => "[object Object]".to_string(),
    }
}

/// Node's `error.message` for a failed fs call: `<ERRNO>: <uv_strerror>,
/// <op> '<path>'` (`ENOENT: no such file or directory, open '/x'`).
///
/// The errno SPELLING comes from `checkpoint-format`'s one table (the
/// cannot-tell vocabulary law). The message BODY is libuv's `uv_strerror`;
/// the Linux errnos this tool can realistically meet are tabled byte-exact,
/// and anything else degrades to the Rust message (classified:
/// non-contractual implementation detail — the path and the code, the parts
/// a reader acts on, are always exact).
pub fn node_fs_error(op: &str, err: &io::Error, path: &Path) -> String {
    let code = checkpoint_format::os_code(err);
    let desc = match code.as_str() {
        "ENOENT" => "no such file or directory",
        "EACCES" => "permission denied",
        "EPERM" => "operation not permitted",
        "EEXIST" => "file already exists",
        "ENOTDIR" => "not a directory",
        "EISDIR" => "illegal operation on a directory",
        "ELOOP" => "too many levels of symbolic links",
        "ENAMETOOLONG" => "name too long",
        "ENOTEMPTY" => "directory not empty",
        "ENOSPC" => "no space left on device",
        "EROFS" => "read-only file system",
        _ => return format!("{code}: {err}, {op} '{}'", path.display()),
    };
    format!("{code}: {desc}, {op} '{}'", path.display())
}

/// `<store>/records` walk, mirroring `listRecords` in the script:
///
/// - An UNREADABLE records directory is a named error
///   (`cannot read <dir>: <node fs message>`) that propagates — never
///   "store has no checkpoints" (the one answer a person running a recovery
///   tool cannot check).
/// - Shard and file enumeration keep the OS read order, like `readdir`
///   (both sides are thin wrappers over `getdents`; ties in the timestamp
///   sort then break identically).
/// - Entries not ending in `.json` are skipped; the id is the filename
///   minus `.json`.
/// - Rows are stably sorted by `String(ts).localeCompare(String(b.ts))`.
///   CLASSIFICATION (non-contractual implementation detail): code-unit
///   ordering is used for the ICU `localeCompare`. For the fixed-width
///   ASCII ISO-8601 timestamps the engine mints, every comparison reaches a
///   digit-vs-digit position where ICU and code-unit order agree; exotic
///   `ts` values (non-ASCII) could order differently.
pub fn list_records(store: &Path) -> Result<Vec<RecordRow>, RecoverError> {
    let records_dir = store.join("records");
    let shards = fs::read_dir(&records_dir).map_err(|err| {
        // HANDLER parity: rethrow as a NAMED error, never an empty-store answer.
        RecoverError::new(format!(
            "cannot read {}: {}",
            records_dir.display(),
            node_fs_error("scandir", &err, &records_dir)
        ))
    })?;
    let mut rows = Vec::new();
    for shard in shards {
        let shard = shard.map_err(|err| node_fs_error("scandir", &err, &records_dir))?;
        let shard_path = shard.path();
        // A non-directory shard entry fails the inner readdir in JS with
        // ENOTDIR, uncaught; here it becomes the same message, same exit path.
        let files =
            fs::read_dir(&shard_path).map_err(|err| node_fs_error("scandir", &err, &shard_path))?;
        for file in files {
            let file = file.map_err(|err| node_fs_error("scandir", &err, &shard_path))?;
            // Node decodes filenames lossily to UTF-8; `to_string_lossy`
            // matches that (non-contractual edge: invalid-UTF-8 names).
            let name = file.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            let id = &name[..name.len() - 5];
            let record_path = shard_path.join(&name);
            let bytes =
                fs::read(&record_path).map_err(|err| node_fs_error("read", &err, &record_path))?;
            // CLASSIFICATION (contract-compatible correction, format-locked):
            // the script's permissive `JSON.parse` is answered by the
            // campaign's restricted-value-model parser (`checkpoint-format`),
            // which refuses floats, lone surrogates, invalid UTF-8, and depth
            // past 1024 — inputs no engine-minted record contains. The JS
            // failure for malformed JSON is an uncaught SyntaxError (exit 1,
            // no receipt); the refusal here takes the same exit path with a
            // typed `json/*` spelling.
            let value =
                parse_json_bytes(&bytes).map_err(|err| RecoverError::new(err.to_string()))?;
            rows.push(record_row(id, value)?);
        }
    }
    // `Array.prototype.sort` has been stable since ES2019; `sort_by_key` is a
    // stable Rust sort, so equal keys keep the read order on both sides.
    rows.sort_by_key(|row| js_display(row.ts.as_ref()));
    Ok(rows)
}

/// The `{id, ts, lanes, record}` row for one parsed record file.
fn record_row(id: &str, value: JsonValue) -> Result<RecordRow, RecoverError> {
    match value {
        // JS `record.ts` on null throws `Cannot read properties of null
        // (reading 'ts')`, uncaught — mirror the message, same exit path.
        JsonValue::Null => Err(RecoverError::new(
            "Cannot read properties of null (reading 'ts')",
        )),
        // A non-object, non-null record (array, string, number) reads `ts`
        // and `lanes` as undefined in JS; treat it as an empty object.
        // (Format-locked edge: minted records are objects.)
        JsonValue::Object(record) => Ok(row_from_object(id, &record)),
        _ => Ok(RecordRow {
            id: id.to_string(),
            ts: None,
            lanes: Vec::new(),
            record: JsonObject::new(),
        }),
    }
}

fn row_from_object(id: &str, record: &JsonObject) -> RecordRow {
    let ts = record.get("ts").cloned();
    // `Object.keys(record.lanes ?? {})`: an absent or null `lanes` yields no
    // keys. A NON-object lanes (format-locked away) would yield index keys in
    // JS (`Object.keys("ab") === ["0","1"]`); classified non-contractual and
    // answered with no keys here.
    let lanes = record
        .get("lanes")
        .and_then(JsonValue::as_object)
        .map(|lanes| lanes.keys().map(str::to_string).collect())
        .unwrap_or_default();
    RecordRow {
        id: id.to_string(),
        ts,
        lanes,
        record: record.clone(),
    }
}

/// `--list` output: one line per record,
/// `<id12>  <ts|"(no timestamp)">  <lanes comma-joined|"(no lanes)">`.
pub fn render_list(rows: &[RecordRow]) -> String {
    let mut out = String::new();
    for row in rows {
        let ts = match &row.ts {
            None | Some(JsonValue::Null) => "(no timestamp)".to_string(),
            Some(value) => js_display(Some(value)),
        };
        let lanes = if row.lanes.is_empty() {
            "(no lanes)".to_string()
        } else {
            row.lanes.join(",")
        };
        out.push_str(&format!("{}  {ts}  {lanes}\n", slice12(&row.id)));
    }
    out
}

/// Ref resolution: exact id, else UNIQUE prefix. More than one prefix match
/// is a refusal listing every candidate — never a best guess, never the
/// first one found (MUTANT:recover-picks-the-first-ambiguous-match).
pub fn find_record<'a>(
    rows: &'a [RecordRow],
    reference: &str,
) -> Result<&'a RecordRow, RecoverError> {
    if let Some(exact) = rows.iter().find(|row| row.id == reference) {
        return Ok(exact);
    }
    let matches: Vec<&RecordRow> = rows
        .iter()
        .filter(|row| row.id.starts_with(reference))
        .collect();
    match matches.len() {
        0 => Err(RecoverError::new(format!("no record matching {reference}"))),
        1 => Ok(matches[0]),
        n => Err(RecoverError::new(format!(
            "{reference} matches {n} checkpoints: {}",
            matches
                .iter()
                .map(|row| slice12(&row.id))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// `<store>/objects/<hash[..2]>/<hash>`, joined exactly like the script's
/// `path.join(store, "objects", hash.slice(0, 2), hash)` — the store side is
/// operator-supplied, so (unlike manifest entry paths) this join is NOT
/// containment-gated, matching the script's trust posture.
pub fn blob_path(store: &Path, hash: &str) -> PathBuf {
    // JS `hash.slice(0, 2)` clamps at the string end; `str::get` does the
    // same without panicking on short or non-ASCII-boundary hashes.
    store
        .join("objects")
        .join(hash.get(..2).unwrap_or(hash))
        .join(hash)
}

/// Read a blob and REFUSE it unless the bytes hash to the name it is filed
/// under (MUTANT:recover-serves-unverified-bytes). The hash is computed by
/// `checkpoint-format`'s `sha256_hex` — the identity-bytes sharing that
/// audit correction 7 justifies; no lane-local hex encoder.
pub fn read_blob(store: &Path, hash: &str) -> Result<Vec<u8>, RecoverError> {
    let path = blob_path(store, hash);
    let bytes = fs::read(&path).map_err(|err| node_fs_error("open", &err, &path))?;
    let actual = sha256_hex(&bytes);
    if actual != hash {
        return Err(RecoverError::new(format!(
            "BLOB CORRUPT: {hash} hashes to {actual}"
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, ts: Option<JsonValue>, lanes: &[&str]) -> RecordRow {
        let mut record = JsonObject::new();
        if let Some(ts) = &ts {
            record.set("ts", ts.clone());
        }
        let mut lanes_obj = JsonObject::new();
        for lane in lanes {
            lanes_obj.set(*lane, JsonObject::new().into());
        }
        record.set("lanes", lanes_obj.into());
        RecordRow {
            id: id.to_string(),
            ts,
            lanes: lanes.iter().map(|s| s.to_string()).collect(),
            record,
        }
    }

    #[test]
    fn find_record_exact_beats_prefix() {
        let rows = vec![
            row("abcdef012345", None, &[]),
            row("abcdef999999", None, &[]),
        ];
        let found = find_record(&rows, "abcdef012345").unwrap();
        assert_eq!(found.id, "abcdef012345");
    }

    #[test]
    fn find_record_unique_prefix() {
        let rows = vec![
            row("abcdef012345", None, &[]),
            row("bbbbbb999999", None, &[]),
        ];
        let found = find_record(&rows, "abcd").unwrap();
        assert_eq!(found.id, "abcdef012345");
    }

    #[test]
    fn find_record_no_match_message() {
        let rows = vec![row("abcdef012345", None, &[])];
        let err = find_record(&rows, "zz").unwrap_err();
        assert_eq!(err.message, "no record matching zz");
    }

    #[test]
    fn find_record_ambiguous_refusal_lists_candidates() {
        // MUTANT:recover-picks-the-first-ambiguous-match
        let rows = vec![
            row("ab0000011111", None, &[]),
            row("ab0000022222", None, &[]),
            row("cc0000033333", None, &[]),
        ];
        let err = find_record(&rows, "ab").unwrap_err();
        assert_eq!(
            err.message,
            "ab matches 2 checkpoints: ab0000011111, ab0000022222"
        );
    }

    #[test]
    fn list_rows_sort_by_string_ts_and_render_placeholders() {
        let rows = vec![
            row(
                "bbbbbbbbbbbb",
                Some(JsonValue::from("2026-08-21T00:00:01.000Z")),
                &["files"],
            ),
            row(
                "aaaaaaaaaaaa",
                Some(JsonValue::from("2026-08-20T00:00:00.000Z")),
                &[],
            ),
            row("cccccccccccc", None, &["env", "files"]),
        ];
        let mut sorted = rows.clone();
        sorted.sort_by_key(|row| js_display(row.ts.as_ref()));
        // "2026-..." < "2026-..." digit-wise; "undefined" (absent ts) sorts last.
        assert_eq!(sorted[0].id, "aaaaaaaaaaaa");
        assert_eq!(sorted[1].id, "bbbbbbbbbbbb");
        assert_eq!(sorted[2].id, "cccccccccccc");
        let rendered = render_list(&sorted);
        assert_eq!(
            rendered,
            "aaaaaaaaaaaa  2026-08-20T00:00:00.000Z  (no lanes)\n\
             bbbbbbbbbbbb  2026-08-21T00:00:01.000Z  files\n\
             cccccccccccc  (no timestamp)  env,files\n"
        );
    }

    #[test]
    fn js_display_matches_string_coercion() {
        assert_eq!(js_display(None), "undefined");
        assert_eq!(js_display(Some(&JsonValue::Null)), "null");
        assert_eq!(js_display(Some(&JsonValue::Int(42))), "42");
        assert_eq!(js_display(Some(&JsonValue::Bool(true))), "true");
        assert_eq!(js_display(Some(&JsonValue::from("x"))), "x");
        assert_eq!(
            js_display(Some(&JsonValue::Array(vec![1.into(), 2.into()]))),
            "1,2"
        );
    }
}
