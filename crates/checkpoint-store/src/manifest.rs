//! Lane-manifest publication — the write half of the lane registry.
//!
//! A record references a lane only as `{codec_version, manifest_hash}` — an
//! engine that does not know a lane never has to parse it to preserve it.
//! The manifest itself is ONE canonical-JSON CAS object:
//! `canonicalBytes({lane, codec_version, payload})`. In a schema 3.x store
//! longer file lists are stored in parts that the payload names.
//!
//! Registration-contract refusals on the write side:
//! - `lane/bad-name` — a lane needs a name;
//! - `lane/bad-codec-version` — an integer codec_version >= 1;
//! - `lane/bad-codec` and `lane/no-blob-refs` guard CODEC OBJECTS
//!   (encode/decode/blobRefs callables). This write side receives
//!   already-encoded payloads and takes no codec objects, so both refusals
//!   are structurally unreachable here: there is no absent codec or absent
//!   blobRefs declaration to refuse. The contract they enforce is carried
//!   by the read side's declared-empty discipline
//!   (`checkpoint_history::lanes::lane_blob_refs`).
//!
//! # Fresh-publish receipt proof (`PublishOptions.expected_content`)
//!
//! Manifest publication rides [`Publisher::publish_bytes`] ("blob" staging),
//! whose options already carry the content expectation computed
//! BEFORE staging — `sha256_hex = sha256(bytes)` under the role-derived
//! `cas-object` budget sized to the payload — so every manifest receipt
//! certifies the PROMOTED bytes at their CAS address, never merely a name
//! (see publish.rs's `object_publish_options`).

use checkpoint_format::error::refusal;
use checkpoint_format::files_list::write_list;
use checkpoint_format::{canonical_bytes, CheckpointError, JsonObject, JsonValue};
use checkpoint_history::lanes::{FILES_CODEC_VERSION, FILES_LANE};

use crate::publish::{PublishBatch, PublishedReceipt, Publisher};

/// One lane's write-side registration facts (`register({name,
/// codecVersion})`, minus the codec object this port does not carry).
#[derive(Debug, Clone)]
pub struct LaneSpec {
    pub name: String,
    pub codec_version: i64,
}

impl LaneSpec {
    pub fn new(name: impl Into<String>, codec_version: i64) -> Self {
        LaneSpec {
            name: name.into(),
            codec_version,
        }
    }

    /// The registration checks that survive the typed shape
    pub fn validate(&self) -> Result<(), CheckpointError> {
        if self.name.is_empty() {
            return Err(checkpoint_format::error::refusal(
                "lane/bad-name",
                "a lane needs a name",
                JsonObject::from([("name", JsonValue::Null)]),
            ));
        }
        if self.codec_version < 1 {
            return Err(checkpoint_format::error::refusal(
                "lane/bad-codec-version",
                format!("lane {} needs an integer codec_version >= 1", self.name),
                JsonObject::from([
                    ("name", JsonValue::from(self.name.as_str())),
                    ("codecVersion", JsonValue::Int(self.codec_version)),
                ]),
            ));
        }
        Ok(())
    }
}

/// The result of one manifest publication: the record-facing entry plus the
/// publication receipt.
#[derive(Debug, Clone)]
pub struct ManifestPublication {
    pub entry: JsonObject,
    pub receipt: PublishedReceipt,
}

/// Encode a lane payload into the CAS; returns the record-facing lane entry.
/// The manifest is canonical bytes of `{lane, codec_version, payload}` stored
/// as ONE whole object. Everything is durable when this returns.
pub fn write_manifest(
    publisher: &Publisher,
    spec: &LaneSpec,
    payload: &JsonValue,
) -> Result<ManifestPublication, CheckpointError> {
    spec.validate()?;
    publisher.with_batch(|batch| write_manifest_in(batch, spec, payload))
}

/// [`write_manifest`] as part of a batch, durable when the batch ends. A file
/// list can go into parts (docs/STORE-FORMAT.md §13) before the manifest that
/// names them. A part the store already has is compared with its stored bytes,
/// and one that is damaged is written anew.
pub(crate) fn write_manifest_in(
    batch: &mut PublishBatch<'_>,
    spec: &LaneSpec,
    payload: &JsonValue,
) -> Result<ManifestPublication, CheckpointError> {
    spec.validate()?;
    let (codec, payload) = match spec.name.as_str() {
        FILES_LANE => files_payload(spec, payload, batch)?,
        _ => (spec.codec_version, payload.clone()),
    };
    let manifest = JsonObject::from([
        ("lane", JsonValue::from(spec.name.as_str())),
        ("codec_version", JsonValue::Int(codec)),
        ("payload", payload),
    ]);
    let bytes = canonical_bytes(&JsonValue::Object(manifest))?;
    // Blobs are staged under the "blob" label.
    let receipt = batch.publish_bytes("blob", &bytes)?;
    Ok(ManifestPublication {
        entry: JsonObject::from([
            ("codec_version", JsonValue::Int(codec)),
            ("manifest_hash", JsonValue::from(receipt.hash.as_str())),
        ]),
        receipt,
    })
}

/// Choose the on-disk codec here for every writer (save, import and rescue).
fn files_payload(
    spec: &LaneSpec,
    payload: &JsonValue,
    batch: &mut PublishBatch<'_>,
) -> Result<(i64, JsonValue), CheckpointError> {
    let entries = payload
        .as_object()
        .and_then(|payload| payload.get("entries"));
    let (Some(JsonValue::Array(rows)), FILES_CODEC_VERSION) = (entries, spec.codec_version) else {
        return Err(refusal(
            "files/bad-manifest",
            format!("a files payload needs a list of entries, and codec {FILES_CODEC_VERSION}"),
            JsonObject::new(),
        ));
    };
    if !batch.allows_files_v2() {
        return Ok((1, payload.clone()));
    }
    let (key, rows) = write_list(rows, &mut |part| {
        Ok(batch.publish_bytes("blob", part)?.hash)
    })?;
    let mut stored = JsonObject::from([(key, rows)]);
    for (key, value) in payload.as_object().into_iter().flat_map(JsonObject::iter) {
        if key != "entries" {
            stored.set(key, value.clone());
        }
    }
    Ok((FILES_CODEC_VERSION, JsonValue::Object(stored)))
}

#[cfg(test)]
#[path = "manifest/tests.rs"]
mod tests;
