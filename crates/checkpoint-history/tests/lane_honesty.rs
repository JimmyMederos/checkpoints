//! Lane-read honesty: the manifest codec cross-checks (a manifest that
//! disagrees with the record entry that named it refuses, never decodes),
//! the absent-vs-unreadable split, and `evidence_complete` next to an
//! unreadable ENV manifest.

mod common;

use checkpoint_format::canonical::canonical_bytes;
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::lanes::{plan_restore, read_manifest, read_manifest_if_present};
use checkpoint_history::{capture_provenance, Error, LaneRegistryReader, StoreReader};
use common::*;

const T0: &str = "2026-08-01T00:00:00.000Z";

fn code_of(err: &Error) -> String {
    err.code_string()
}

fn entry(codec: Option<JsonValue>, hash: &str) -> JsonValue {
    let mut o = JsonObject::from([("manifest_hash", JsonValue::from(hash))]);
    if let Some(c) = codec {
        o.set("codec_version", c);
    }
    JsonValue::Object(o)
}

fn raw_manifest(paths: &checkpoint_format::StorePaths, manifest: JsonValue) -> String {
    write_blob(paths, &canonical_bytes(&manifest).unwrap())
}

fn manifest_obj(lane: Option<&str>, codec: Option<JsonValue>, payload: JsonValue) -> JsonValue {
    let mut o = JsonObject::from([("payload", payload)]);
    if let Some(l) = lane {
        o.set("lane", JsonValue::from(l));
    }
    if let Some(c) = codec {
        o.set("codec_version", c);
    }
    JsonValue::Object(o)
}

fn state_payload() -> JsonValue {
    JsonValue::Object(JsonObject::from([("floors", JsonValue::Array(vec![]))]))
}

/// Mint a record whose `state` lane entry is `entry`, read it back.
fn read_state(
    tag: &str,
    manifest: Option<JsonValue>,
    codec: Option<JsonValue>,
) -> Result<JsonValue, Error> {
    let root = temp_store(tag);
    let paths = paths_of(&root);
    let hash = match manifest {
        Some(m) => raw_manifest(&paths, m),
        None => "ab".repeat(32),
    };
    let minted = mint_record(
        &paths,
        T0,
        &[],
        JsonObject::from([("state", entry(codec, &hash))]),
        tag,
    );
    let store = StoreReader::new(&root);
    let record = store
        .records
        .read(&checkpoint_format::RecordId::new(minted.id).unwrap())
        .unwrap();
    read_manifest(&store.blobs, &store.registry, &record, "state")
}

fn good_manifest() -> JsonValue {
    manifest_obj(Some("state"), Some(JsonValue::Int(1)), state_payload())
}

#[test]
fn a_consistent_manifest_still_reads() {
    let got = read_state("lh-ok", Some(good_manifest()), Some(JsonValue::Int(1))).unwrap();
    assert!(got.as_object().unwrap().get("floors").is_some());
}

#[test]
fn record_entry_codec_version_must_be_an_integer_at_least_one() {
    for (tag, codec) in [
        ("lh-rc-missing", None),
        ("lh-rc-null", Some(JsonValue::Null)),
        ("lh-rc-str", Some(JsonValue::from("1"))),
        ("lh-rc-zero", Some(JsonValue::Int(0))),
        ("lh-rc-neg", Some(JsonValue::Int(-3))),
    ] {
        let err = read_state(tag, Some(good_manifest()), codec).unwrap_err();
        assert_eq!(code_of(&err), "lane/bad-record-codec-version", "{tag}");
    }
}

#[test]
fn too_new_record_codec_is_still_too_new() {
    let err = read_state("lh-new", Some(good_manifest()), Some(JsonValue::Int(2))).unwrap_err();
    assert_eq!(code_of(&err), "lane/codec-too-new");
}

#[test]
fn manifest_must_be_an_object() {
    let err = read_state(
        "lh-arr",
        Some(JsonValue::Array(vec![])),
        Some(JsonValue::Int(1)),
    )
    .unwrap_err();
    assert_eq!(code_of(&err), "lane/bad-manifest");
}

#[test]
fn manifest_lane_must_match_the_lane_asked_for() {
    for (tag, lane) in [("lh-ml-other", Some("files")), ("lh-ml-none", None)] {
        let m = manifest_obj(lane, Some(JsonValue::Int(1)), state_payload());
        let err = read_state(tag, Some(m), Some(JsonValue::Int(1))).unwrap_err();
        assert_eq!(code_of(&err), "lane/manifest-lane-mismatch", "{tag}");
    }
}

#[test]
fn manifest_codec_version_must_be_an_integer_at_least_one() {
    for (tag, codec) in [
        ("lh-mc-missing", None),
        ("lh-mc-null", Some(JsonValue::Null)),
        ("lh-mc-str", Some(JsonValue::from("1"))),
        ("lh-mc-zero", Some(JsonValue::Int(0))),
    ] {
        let m = manifest_obj(Some("state"), codec, state_payload());
        let err = read_state(tag, Some(m), Some(JsonValue::Int(1))).unwrap_err();
        assert_eq!(code_of(&err), "lane/bad-manifest-codec-version", "{tag}");
    }
}

#[test]
fn manifest_codec_must_equal_the_record_entrys() {
    // Entry says 1, manifest claims 2 (a header disagreeing with its index).
    let m = manifest_obj(Some("state"), Some(JsonValue::Int(2)), state_payload());
    let err = read_state("lh-mm", Some(m), Some(JsonValue::Int(1))).unwrap_err();
    assert_eq!(code_of(&err), "lane/manifest-codec-mismatch");
}

#[test]
fn plan_restore_refuses_a_malformed_record_codec_version() {
    let root = temp_store("lh-plan");
    let paths = paths_of(&root);
    let hash = raw_manifest(&paths, good_manifest());
    let minted = mint_record(
        &paths,
        T0,
        &[],
        JsonObject::from([("files", entry(Some(JsonValue::from("1")), &hash))]),
        "lh-plan",
    );
    let store = StoreReader::new(&root);
    let record = store
        .records
        .read(&checkpoint_format::RecordId::new(minted.id).unwrap())
        .unwrap();
    let err = plan_restore(&record, &LaneRegistryReader::engine_lanes(), None).unwrap_err();
    assert_eq!(code_of(&err), "lane/bad-record-codec-version");
}

#[test]
fn only_an_absent_lane_is_none() {
    let root = temp_store("lh-ifp");
    let paths = paths_of(&root);
    let hash = raw_manifest(&paths, JsonValue::Array(vec![])); // corrupt state lane
    let minted = mint_record(
        &paths,
        T0,
        &[],
        JsonObject::from([("state", entry(Some(JsonValue::Int(1)), &hash))]),
        "lh-ifp",
    );
    let store = StoreReader::new(&root);
    let record = store
        .records
        .read(&checkpoint_format::RecordId::new(minted.id).unwrap())
        .unwrap();
    // The lane the record does NOT carry: a real absence.
    assert!(
        read_manifest_if_present(&store.blobs, &store.registry, &record, "files")
            .unwrap()
            .is_none()
    );
    // The lane it carries but cannot be read: an error, never "none".
    let err =
        read_manifest_if_present(&store.blobs, &store.registry, &record, "state").unwrap_err();
    assert_eq!(code_of(&err), "lane/bad-manifest");
}

fn env_payload() -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("capture_id", JsonValue::from("cap-1")),
        ("captured_at", JsonValue::from(T0)),
        ("providers", JsonValue::Array(vec![])),
    ]))
}

fn provenance_of(tag: &str, manifest: JsonValue) -> JsonValue {
    let root = temp_store(tag);
    let paths = paths_of(&root);
    let hash = raw_manifest(&paths, manifest);
    let minted = mint_record(
        &paths,
        T0,
        &[],
        JsonObject::from([("env", entry(Some(JsonValue::Int(1)), &hash))]),
        tag,
    );
    let store = StoreReader::new(&root);
    let record = store
        .records
        .read(&checkpoint_format::RecordId::new(minted.id).unwrap())
        .unwrap();
    capture_provenance(&store, &record).unwrap()
}

#[test]
fn evidence_is_not_complete_when_the_env_manifest_is_unreadable() {
    // A validly hashed manifest that names another lane: unreadable.
    let bad = manifest_obj(Some("files"), Some(JsonValue::Int(1)), env_payload());
    let p = provenance_of("lh-ev-bad", bad);
    let o = p.as_object().unwrap();
    let codes: Vec<String> = o
        .get("notices")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n.as_object()?.get("code")?.as_str().map(str::to_string))
        .collect();
    assert!(
        codes.contains(&"env/capture-unreadable".to_string()),
        "{codes:?}"
    );
    assert_eq!(
        o.get("evidence_complete"),
        Some(&JsonValue::Bool(false)),
        "unreadable manifest cannot claim complete evidence"
    );
}

#[test]
fn evidence_is_complete_for_a_readable_manifest_with_nothing_pruned() {
    let good = manifest_obj(Some("env"), Some(JsonValue::Int(1)), env_payload());
    let p = provenance_of("lh-ev-good", good);
    assert_eq!(
        p.as_object().unwrap().get("evidence_complete"),
        Some(&JsonValue::Bool(true))
    );
}
