//! Verify and prove answer journeys.

use std::path::Path;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{ContentHash, RecordId};
use checkpoint_history::error::Error;
use checkpoint_history::lanes::FILES_LANE;
use checkpoint_history::read_manifest;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::envelope::{KeyProvider, StaticKeyProvider};
use checkpoint_integrity::prove::prove_checkpoint;
use checkpoint_integrity::verify::verify_store;

use super::semantics::field;
use super::{thrown, Produced};
use crate::expected::ExpectedDoc;
use crate::inventory::Fixture;

pub(super) fn verify_answer(
    store: &StoreReader,
    expected: &ExpectedDoc,
    with_key: bool,
    now: f64,
) -> Result<JsonValue, Error> {
    let key_id = expected
        .constant_str("key_id")
        .unwrap_or_else(|_| "conformance-key".to_string());
    let key_version = expected
        .constant_str("key_version")
        .unwrap_or_else(|_| "1".to_string());
    let provider =
        with_key.then(|| StaticKeyProvider::new().insert(&key_id, &key_version, &[0x03; 32]));
    verify_store(
        store,
        provider.as_ref().map(|p| p as &dyn KeyProvider),
        true,
        || now,
    )
}

// ---- prove ------------------------------------------------------------------

/// The `note` strings are part of the wire shape: the generator wrote them
/// (`gen/generate.mjs` `proveOnCopy` / the prove-recovery spec), so the Rust
/// legs emit them verbatim.
const PROVE_ON_COPY_NOTE: &str = "run against a throwaway fs.cp copy of the fixture under .work (deleted afterwards): prove reads through the CAS, which quarantines a corrupt blob, so it must never run against the fixture itself";
const PROVE_DAMAGED_COPY_NOTE: &str = "one content blob overwritten in a throwaway fs.cp copy under .work (deleted afterwards); the copy's CAS quarantined it on read";

/// Replace the scratch `work` path with the generator's `$WORK` token
/// everywhere it was embedded (verdict `target`, refusal `detail.target`,
/// quarantine paths) — the same normalization the generator's
/// `makeNormalizer` applied on the JS side.
pub(super) fn normalize_work(value: &JsonValue, work: &Path) -> JsonValue {
    let Ok(text) = checkpoint_format::stringify_json(value) else {
        return value.clone();
    };
    let replaced = text.replace(work.to_string_lossy().as_ref(), "$WORK");
    checkpoint_format::parse_json(&replaced).unwrap_or(value.clone())
}

/// A verb result — success or refusal — with `$WORK` normalization applied
/// either way (a refusal's detail embeds the same scratch paths).
pub(super) fn prove_attempt(result: Result<JsonValue, Error>, work: &Path) -> Produced {
    let value = match result {
        Ok(value) => value,
        Err(err) => thrown(&err),
    };
    Produced::Answer(normalize_work(&value, work))
}

/// Recursive directory copy for the throwaway fixture copies (the JS
/// generator's `fs.cp(..., {recursive: true})`).
pub(super) fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("prove scratch mkdir");
    for entry in std::fs::read_dir(from).expect("prove scratch readdir") {
        let entry = entry.expect("prove scratch readdir entry");
        let dest = to.join(entry.file_name());
        if entry.file_type().expect("prove scratch file_type").is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).expect("prove scratch copy");
        }
    }
}

/// `answers.prove` / `answers.prove_no_files_lane`: `proveCheckpoint({store,
/// ref: null, into, now})` with `into` at the generator's `$WORK/prove-<name>`
/// (`gen/generate.mjs` `proveAnswer`). Read-only against the fixture on every
/// store shape: the rehearsal writes only under `into`, and the read-only
/// nucleus never quarantines — on a damaged store Rust REFUSES where the JS
/// engine quarantined (the `compare_corrupt_cause` tolerance pins that
/// divergence). The hash gate's before/after bracket is the tripwire. The
/// generator captures the same answer through a throwaway copy
/// (`proveDamagedAnswer`) because the JS engine's capture WOULD quarantine.
pub(super) fn prove_answer(store: &StoreReader, name: &str, work: &Path, now: f64) -> Produced {
    let into = work.join(format!("prove-{name}"));
    prove_attempt(
        prove_checkpoint(store, None, Some(&into), false, None, || now),
        work,
    )
}

/// `answers.prove_on_copy` (`gen/generate.mjs` `proveOnCopy`): the fixture is
/// deliberately damaged, so the rehearsal runs against a throwaway copy at
/// `$WORK/prove-copy-<name>/store` — the committed fixture is never touched.
pub(super) fn prove_on_copy_answer(fixture: &Fixture, work: &Path, now: f64) -> Produced {
    let scratch = work.join(format!("prove-copy-{}", fixture.name));
    let copy_root = scratch.join("store");
    copy_dir(&fixture.store_dir, &copy_root);
    let copy = StoreReader::new(&copy_root);
    let into = scratch.join("into");
    let result = prove_checkpoint(&copy, None, Some(&into), false, None, || now);
    let wrapped = JsonValue::Object(JsonObject::from([
        ("note", JsonValue::from(PROVE_ON_COPY_NOTE)),
        (
            "result",
            match result {
                Ok(value) => value,
                Err(err) => thrown(&err),
            },
        ),
    ]));
    Produced::Answer(normalize_work(&wrapped, work))
}

/// `answers.prove_damaged_copy` (the prove-recovery spec): one content blob —
/// hello.txt's, from the tip record's files manifest — overwritten with same-
/// length 0x58 bytes in a throwaway copy at `$WORK/prove-recovery-damaged`,
/// then proved. The refusal (`prove/restore-refused` over `cas/corrupt-object`)
/// IS the pinned recovery path.
pub(super) fn prove_damaged_copy_answer(fixture: &Fixture, work: &Path, now: f64) -> Produced {
    let scratch = work.join("prove-recovery-damaged");
    let copy_root = scratch.join("store");
    copy_dir(&fixture.store_dir, &copy_root);
    let copy = StoreReader::new(&copy_root);
    let head = copy.heads.read("main").expect("prove-recovery head main");
    let id = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("prove-recovery head carries checkpoint_id");
    let record = copy
        .records
        .read(&RecordId::new(id).expect("prove-recovery tip id"))
        .expect("prove-recovery tip record");
    let payload = read_manifest(&copy.blobs, &copy.registry, &record, FILES_LANE)
        .expect("prove-recovery files manifest");
    let hash = field(&payload, "entries")
        .and_then(JsonValue::as_array)
        .expect("files manifest carries entries")
        .iter()
        .filter(|entry| field(entry, "path").and_then(JsonValue::as_str) == Some("hello.txt"))
        .find_map(|entry| field(entry, "hash").and_then(JsonValue::as_str))
        .expect("hello.txt carries a hash")
        .to_string();
    let hash = ContentHash::new(hash).expect("hello.txt hash is an address");
    let blob = copy.blobs.path_for(&hash);
    let size = std::fs::metadata(&blob).expect("blob stat").len();
    std::fs::write(&blob, vec![0x58u8; size as usize]).expect("damage the copy's blob");

    let into = scratch.join("into");
    let result = prove_checkpoint(&copy, None, Some(&into), false, None, || now);
    let wrapped = JsonValue::Object(JsonObject::from([
        ("note", JsonValue::from(PROVE_DAMAGED_COPY_NOTE)),
        (
            "result",
            match result {
                Ok(value) => value,
                Err(err) => thrown(&err),
            },
        ),
    ]));
    Produced::Answer(normalize_work(&wrapped, work))
}
