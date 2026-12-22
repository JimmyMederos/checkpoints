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
