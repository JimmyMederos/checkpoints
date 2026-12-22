//! Recovering a checkpoint whose file list is stored in parts (codec 2):
//! a part that is lost costs the files it names and no others.

mod common;

use std::path::{Path, PathBuf};

use checkpoint_format::files_list::write_list;
use checkpoint_format::{canonicalize, sha256_hex, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::{recover, Outcome};
use common::{mint_record_with_codec, put_blob, TempDir};

const FILES: usize = 300;

fn name(at: usize) -> String {
    format!("dir/{at:04}")
}

fn object(store: &Path, id: &str) -> PathBuf {
    store.join("objects").join(&id[..2]).join(id)
}

/// A checkpoint of [`FILES`] files: its id, and its parts as (id, bytes).
fn checkpoint(store: &Path, codec: i64) -> (String, Vec<(String, String)>) {
    let rows: Vec<JsonValue> = (0..FILES)
        .map(|at| {
            let content = format!("content {at}\n");
            JsonValue::Object(JsonObject::from([
                ("hash", JsonValue::from(put_blob(store, content.as_bytes()))),
                ("kind", JsonValue::from("file")),
                ("path", JsonValue::from(name(at))),
                ("size", JsonValue::Int(content.len() as i64)),
            ]))
        })
        .collect();
    let mut parts = Vec::new();
    let (key, rows) = write_list(&rows, &mut |bytes| {
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        parts.push((put_blob(store, bytes), text));
        ContentHash::new(sha256_hex(bytes))
    })
    .unwrap();
    let rows = canonicalize(&rows).unwrap();
    let manifest = format!(r#"{{"codec_version":{codec},"payload":{{"{key}":{rows}}}}}"#);
    let manifest = put_blob(store, manifest.as_bytes());
    (mint_record_with_codec(store, &manifest, codec), parts)
}

fn run(store: &Path, id: &str, out: &Path) -> Outcome {
    recover(store, id, Some(out), false, &BudgetPolicy::new(), false).unwrap()
}

fn recovered(out: &Path) -> usize {
    std::fs::read_dir(out.join("dir")).unwrap().count()
}

#[test]
fn every_file_of_a_list_in_parts_comes_back() {
    let dir = TempDir::new("list-parts");
    let store = dir.path().join(".checkpoints");
    let (id, parts) = checkpoint(&store, 2);
    assert!(parts.len() > 20);
    let out = dir.path().join("out");
    let outcome = run(&store, &id, &out);
    assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt_json);
    assert_eq!((outcome.receipt.entries, recovered(&out)), (FILES, FILES));
    let last = std::fs::read_to_string(out.join(name(FILES - 1))).unwrap();
    assert_eq!(last, format!("content {}\n", FILES - 1));
    // The payload does not say when it was: the record does.
    assert_eq!(
        outcome.receipt.captured_at,
        Some(JsonValue::from("2026-08-21T02:00:01.000Z"))
    );
}

#[test]
fn a_lost_part_costs_its_own_files_and_is_named_by_them() {
    let dir = TempDir::new("list-lost");
    let store = dir.path().join(".checkpoints");
    let (id, parts) = checkpoint(&store, 2);
    let (part, text) = parts
        .iter()
        .find(|(_, text)| text.contains("\"dir/0100\""))
        .unwrap();
    let lost = text.matches("\"path\"").count();
    assert!(lost > 0 && lost < 100, "{lost}");
    for (tag, bytes) in [("missing", None), ("damaged", Some("not it"))] {
        match bytes {
            Some(bytes) => std::fs::write(object(&store, part), bytes).unwrap(),
            None => std::fs::remove_file(object(&store, part)).unwrap(),
        }
        let out = dir.path().join(tag);
        let outcome = run(&store, &id, &out);
        assert_eq!(outcome.exit_code, 1, "{tag}");
        assert_eq!(recovered(&out), FILES - lost, "{tag}");
        assert!(!out.join(name(100)).exists());
        let bad = &outcome.receipt.bad;
        assert_eq!(bad.len(), 1, "{tag}: {bad:?}");
        assert!(bad[0].path.starts_with("the files from \"dir/"), "{bad:?}");
        assert!(bad[0].error.contains(part.as_str()), "{bad:?}");
    }
}

#[test]
fn a_newer_codec_is_refused_as_that_and_writes_nothing() {
    let dir = TempDir::new("list-newer");
    let store = dir.path().join(".checkpoints");
    let (id, _) = checkpoint(&store, 3);
    let out = dir.path().join("out");
    let policy = BudgetPolicy::new();
    let error = recover(&store, &id, Some(&out), false, &policy, false).unwrap_err();
    let said = error.to_string();
    assert!(said.contains("codec v3"), "{said}");
    assert!(said.contains("not damaged"), "{said}");
    assert!(!out.exists());
}

/// A checkpoint whose list has these top rows, as (first, part).
fn hostile(store: &Path, more: &str, rows: &[(&str, &str)]) -> String {
    let rows = rows_of_parts(rows);
    let manifest = format!(r#"{{"codec_version":2,"payload":{{{more}"parts":{rows}}}}}"#);
    let manifest = put_blob(store, manifest.as_bytes());
    mint_record_with_codec(store, &manifest, 2)
}

fn rows_of_parts(rows: &[(&str, &str)]) -> String {
    let row = |(first, hash): &(&str, &str)| format!(r#"{{"first":"{first}","hash":"{hash}"}}"#);
    format!("[{}]", rows.iter().map(row).collect::<Vec<_>>().join(","))
}

fn put_files(store: &Path, paths: &[&str]) -> String {
    let hash = put_blob(store, b"content");
    let row =
        |path: &&str| format!(r#"{{"hash":"{hash}","kind":"file","path":"{path}","size":7}}"#);
    let rows: Vec<_> = paths.iter().map(row).collect();
    put_blob(
        store,
        format!(r#"{{"files":[{}]}}"#, rows.join(",")).as_bytes(),
    )
}

/// The same part twice on each of 20 levels, in a store of a few kilobytes: a
/// million ways to its files.
#[test]
fn a_part_named_twice_on_every_level_is_read_once_and_ends() {
    let dir = TempDir::new("list-shared");
    let store = dir.path().join(".checkpoints");
    let mut part = put_files(&store, &["a", "b"]);
    for level in 0..20 {
        let second = format!("c{level:02}");
        let rows = rows_of_parts(&[("a", &part), (&second, &part)]);
        part = put_blob(&store, format!(r#"{{"parts":{rows}}}"#).as_bytes());
    }
    let id = hostile(&store, "", &[("a", &part)]);
    let out = dir.path().join("out");
    let outcome = run(&store, &id, &out);
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.entries, 2);
    assert_eq!(outcome.receipt.bad.len(), 20, "each wrong place once");
}

#[test]
fn no_file_is_written_from_a_part_that_is_reported_lost() {
    let dir = TempDir::new("list-outside");
    let store = dir.path().join(".checkpoints");
    let ax = put_files(&store, &["a", "x"]);
    let m = put_files(&store, &["m"]);
    let id = hostile(&store, "", &[("a", &ax), ("m", &m)]);
    let out = dir.path().join("out");
    let outcome = run(&store, &id, &out);
    assert_eq!((outcome.exit_code, outcome.receipt.entries), (1, 1));
    assert!(outcome.receipt.bad[0].path.contains("\"a\""));
    assert!(out.join("m").exists());
    assert!(!out.join("a").exists() && !out.join("x").exists());
}

/// ckpt refuses such a payload, and so does this program.
#[test]
fn a_list_in_parts_beside_entries_is_refused() {
    let dir = TempDir::new("list-entries");
    let store = dir.path().join(".checkpoints");
    let a = put_files(&store, &["a"]);
    let id = hostile(&store, r#""entries":[],"#, &[("a", &a)]);
    let out = dir.path().join("out");
    let policy = BudgetPolicy::new();
    let error = recover(&store, &id, Some(&out), false, &policy, false).unwrap_err();
    assert!(error.to_string().contains("\"entries\""), "{error}");
    assert!(!out.exists());
}

/// A part that is too large to read is not lost: the program refuses, says how to
/// raise the limit, and writes nothing.
#[test]
fn a_part_beyond_the_limit_is_refused_and_not_called_lost() {
    let dir = TempDir::new("list-large");
    let store = dir.path().join(".checkpoints");
    let large = sha256_hex(b"stands for a large part");
    let b = put_files(&store, &["b"]);
    let id = hostile(&store, "", &[("a", &large), ("b", &b)]);
    let file = object(&store, &large);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let file = std::fs::File::create(file).unwrap();
    // The second is less than the limit by itself, but not with the list before it.
    let limit = checkpoint_fs::ByteBudget::FILES_MANIFEST.bytes;
    for size in [limit + 1, limit] {
        file.set_len(size).unwrap(); // takes no space
        let out = dir.path().join("out");
        let policy = BudgetPolicy::new();
        let error = recover(&store, &id, Some(&out), false, &policy, false).unwrap_err();
        let said = error.to_string();
        assert!(said.contains("files-manifest"), "{size}: {said}");
        assert!(said.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"), "{said}");
        assert!(!out.exists(), "{size}");
    }
}
