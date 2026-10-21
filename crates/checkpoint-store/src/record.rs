//! Immutable record publication — the write side of `records.mjs`
//! (`mint`, `src/records.mjs:243-283`).
//!
//! Law 2 of the spec lives here too: records are never mutated or
//! overwritten, everything writes exactly once. The mint protocol:
//!
//! 1. `timeline_id` is RESERVED (`"default"` only) — refused
//!    `record/timeline-reserved` before anything else;
//! 2. parents must be an array of ≤ 1 ids (`record/bad-parents` /
//!    `record/multi-parent-unsupported`), all present
//!    (`record/unknown-parent`);
//! 3. draft `{schema_version, project_id, root_id, producer{app,version},
//!    ts, parents, timeline_id, lanes}` → `id = sha256(canonical(draft))`;
//! 4. identical content already stored returns the existing read,
//!    idempotently;
//! 5. acyclicity over the parent chain BEFORE the write (`record/cycle`) —
//!    reused verbatim from `checkpoint-history`'s tested walk;
//! 6. `short_serial`: ≥ 8 hex chars, extended while colliding among
//!    SAME-SHARD sibling ids only (also reused read-pure from history);
//! 7. `integrity = sha256(canonical(record − ["integrity"]))`;
//! 8. full durable write of `records/<hh>/<id>.json`.
//!
//! Typed-signature note: JS refuses `record/bad-parents` ("parents must be
//! an array") for a non-array argument. This API takes `Vec<String>`, so a
//! non-array parents value is unrepresentable — the code stays owned by
//! [`checkpoint_format::records`] and by callers that hold raw values.
//! Every other refusal is reachable and pinned below.
//!
//! The cycle guard cannot fire through honest mints: an id hashes OVER its
//! parents array, so a genuine cycle needs a SHA-256 fixed point (see the
//! long comment in `records.mjs`). The reuse of history's guard keeps the
//! edited-store/corrupt-backup posture without duplicating its tests.
//!
//! # Fresh-write receipt proof (`PublishOptions.expected_content`)
//!
//! The mint's durable write carries a [`ContentExpectation`] computed BEFORE
//! staging (`sha256_hex(bytes)` over the very bytes being written) under the
//! `record` role budget ([`ByteBudget::RECORD`]), so the post-promote
//! verification stream-hashes the PROMOTED bytes before any success: a
//! record receipt certifies the bytes visible at `records/<hh>/<id>.json`,
//! never merely a name. `store.json` writes flow through the same helper
//! under the `store-config` role ([`ByteBudget::STORE_CONFIG`]); lane
//! manifests ride `Publisher::publish_bytes`, which already supplies the
//! `cas-object` expectation.
//!
//! Placement note: [`crate::publish`] is another hardening lane's file, so
//! the options-parameterized durable write lives HERE as this lane's
//! extension rather than as a parameter on
//! `durable_write_via_tmp_verified` (whose behavior is unchanged for any
//! caller that does not adopt it). Staging names are minted from the process
//! default OS-entropy source (`random/entropy-unavailable` refuses typed);
//! the per-publisher injected-source seam remains owned by `publish_bytes`,
//! whose staging path is the one the entropy killing-tests pin.

use checkpoint_format::records::{
    compute_id, compute_integrity, decode_record, CheckpointRecord, RESERVED_TIMELINE_ID,
    SCHEMA_VERSION,
};
use checkpoint_format::{
    canonical_bytes, canonicalize, sha256_hex, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, ContentExpectation, PublishOptions};
use checkpoint_history::records::RecordStoreReader;

use crate::publish::Publisher;

/// Write-or-nothing publication of a small entity WITH a content
/// expectation: tmp/-staged,
/// exclusive create, fsync, cross-directory promote, dest-dir sync — all
/// through the rooted authority), plus `expected_content` carrying the
/// sha256 of the bytes computed BEFORE staging under the caller's role
/// budget. The post-promote verification therefore refuses typed
/// (`fs/promote-unverified`) if anything but exactly these bytes is visible
/// at the final name when the receipt would issue.
pub(crate) fn durable_write_via_tmp_verified(
    publisher: &Publisher,
    target_rel: &str,
    bytes: &[u8],
    budget: ByteBudget,
) -> Result<(), CheckpointError> {
    checkpoint_fs::validate_rel_path(target_rel)?;
    let expected_sha256 = sha256_hex(bytes);
    let (parent_rel, final_name) = match target_rel.rsplit_once('/') {
        Some((parent, name)) => (parent.to_string(), name.to_string()),
        None => (String::new(), target_rel.to_string()),
    };
    let staging_source = crate::rand::default_source();
    let staging = crate::rand::try_staging_name(staging_source.as_ref(), "write")?;
    let options = PublishOptions {
        fsync: true,
        on_boundary: None,
        on_pre_promote: None,
        expected_content: Some(ContentExpectation {
            sha256_hex: &expected_sha256,
            budget,
        }),
    };
    publisher
        .rooted()
        .stage_named_publication("tmp", &staging, bytes, options)?
        .promote(&parent_rel, &final_name, options)?;
    Ok(())
}

/// A failure from the read-pure history helpers this mint reuses, flattened
/// into the one error type this crate speaks.
pub(crate) fn flatten(err: checkpoint_history::error::Error) -> CheckpointError {
    err.into_checkpoint("store read")
}

/// Everything `mint` needs, mirroring its destructured argument
/// (`src/records.mjs:245`). `timeline_id` defaults to the reserved constant,
/// like the JS default parameter.
#[derive(Debug, Clone)]
pub struct MintArgs<'a> {
    pub project_id: &'a str,
    pub root_id: &'a str,
    pub producer_app: &'a str,
    pub producer_version: &'a str,
    pub ts: &'a str,
    pub parents: Vec<String>,
    pub timeline_id: Option<&'a str>,
    pub lanes: JsonObject,
    /// An optional human note. Absent from the record when `None`, so a
    /// record minted without one is byte-identical to what older versions
    /// wrote, and its id is unchanged.
    pub message: Option<&'a str>,
}

impl<'a> MintArgs<'a> {
    /// A no-lane, no-parent mint with fixed identity fields — the shape the
    /// tests and simple callers need.
    pub fn new(project_id: &'a str, root_id: &'a str, ts: &'a str) -> Self {
        MintArgs {
            project_id,
            root_id,
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parents: Vec::new(),
            timeline_id: None,
            message: None,
            lanes: JsonObject::new(),
        }
    }

    /// The canonical draft WITHOUT derived keys — exactly the object
    /// `computeId` hashes (`src/records.mjs:264-276`).
    pub(crate) fn draft(&self, timeline: &str) -> JsonObject {
        let mut draft = JsonObject::from([
            ("schema_version", JsonValue::from(SCHEMA_VERSION)),
            ("project_id", JsonValue::from(self.project_id)),
            ("root_id", JsonValue::from(self.root_id)),
            (
                "producer",
                JsonValue::Object(JsonObject::from([
                    ("app", JsonValue::from(self.producer_app)),
                    ("version", JsonValue::from(self.producer_version)),
                ])),
            ),
            ("ts", JsonValue::from(self.ts)),
            (
                "parents",
                JsonValue::Array(
                    self.parents
                        .iter()
                        .map(|p| JsonValue::from(p.as_str()))
                        .collect(),
                ),
            ),
            ("timeline_id", JsonValue::from(timeline)),
            ("lanes", JsonValue::Object(self.lanes.clone())),
        ]);
        if let Some(message) = self.message {
            draft.set("message", JsonValue::from(message));
        }
        draft
    }
}

/// The outcome of a mint: the verified record plus whether THIS call wrote
/// it (`created: false` means an identical record already existed and the
/// stored read came back — receipts are lightweight data, never ceremony).
#[derive(Debug, Clone)]
pub struct MintedRecord {
    pub record: CheckpointRecord,
    pub created: bool,
}

/// The records half of the store writer: composes the read-pure history
/// readers (shard scans, serial minting, cycle guard) with this crate's
/// durable publication.
pub struct RecordWriter<'a> {
    publisher: &'a Publisher,
    reader: RecordStoreReader,
}

impl<'a> RecordWriter<'a> {
    pub fn new(publisher: &'a Publisher) -> Self {
        RecordWriter {
            publisher,
            reader: RecordStoreReader::new(&publisher.paths().records_dir),
        }
    }

    /// Mint and write a checkpoint record (`RecordStore.mint`,
    /// `src/records.mjs:243-283`). Parents are validated, content-addressed,
    /// checked for cycles, serialized uniquely, stamped, and durably written
    /// — in exactly that order.
    pub fn mint(&self, args: &MintArgs<'_>) -> Result<MintedRecord, CheckpointError> {
        // §1: timeline_id is RESERVED — constant in v1. Checked first, like
        // the JS (`MUTANT:timeline-id-unenforced` guards this line).
        let timeline = args.timeline_id.unwrap_or(RESERVED_TIMELINE_ID);
        if timeline != RESERVED_TIMELINE_ID {
            // JSON.stringify(timelineId): our typed entry is a string, whose
            // stringify is the quoted literal — canonicalize emits exactly it.
            let got =
                canonicalize(&JsonValue::from(timeline)).unwrap_or_else(|_| timeline.to_string());
            return Err(checkpoint_format::error::refusal(
                "record/timeline-reserved",
                format!(
                    "timeline_id is reserved in v1 and must be \"{RESERVED_TIMELINE_ID}\"; got {got}"
                ),
                JsonObject::from([
                    ("timeline_id", JsonValue::from(timeline)),
                    ("reserved", JsonValue::from(RESERVED_TIMELINE_ID)),
                ]),
            ));
        }
        // §2: v1 enforces a single parent; the array is the forward-compatible
        // shape. (`record/bad-parents` is unrepresentable here — see module docs.)
        if args.parents.len() > 1 {
            return Err(checkpoint_format::error::refusal(
                "record/multi-parent-unsupported",
                "v1 enforces a single parent; the array is the forward-compatible shape",
                JsonObject::from([(
                    "parents",
                    JsonValue::Array(
                        args.parents
                            .iter()
                            .map(|p| JsonValue::from(p.as_str()))
                            .collect(),
                    ),
                )]),
            ));
        }
        // §3: every named parent must be present. ENOENT is absence; any
        // other read error propagates (never reads as "no such parent").
        for parent in &args.parents {
            let pid = checkpoint_format::RecordId::new(parent.clone())?;
            if !self.reader.has(&pid).map_err(flatten)? {
                return Err(unknown_parent_error(parent));
            }
        }

        let draft = args.draft(timeline);
        let id = compute_id(&draft)?;

        // Identical content, identical address: the stored read comes back.
        if self.reader.has(&id).map_err(flatten)? {
            let record = self.reader.read(&id).map_err(flatten)?;
            return Ok(MintedRecord {
                record,
                created: false,
            });
        }

        // Cycle guard BEFORE the write (the JS comment block explains why it
        // exists at all given content addressing).
        self.reader
            .assert_acyclic(id.as_str(), &args.parents)
            .map_err(flatten)?;

        // Short serial: unique among SAME-SHARD siblings only (mintSerial).
        let short_serial = self.reader.mint_serial(id.as_str()).map_err(flatten)?;

        let mut record = draft;
        record.set("id", JsonValue::from(id.as_str()));
        record.set("short_serial", JsonValue::from(short_serial.as_str()));
        let integrity = compute_integrity(&record)?;
        record.set("integrity", JsonValue::from(integrity.as_str()));

        let bytes = canonical_bytes(&JsonValue::Object(record.clone()))?;
        let rel = format!("records/{}/{}.json", id.shard(), id.as_str());
        durable_write_via_tmp_verified(self.publisher, &rel, &bytes, ByteBudget::RECORD)?;

        // The returned value is the record AS WRITTEN — decoded back through
        // the strict gate so the receipt can never disagree with the bytes.
        let text = String::from_utf8(bytes).map_err(|_| json_invalid_utf8())?;
        Ok(MintedRecord {
            record: decode_record(&text)?,
            created: true,
        })
    }
}

fn unknown_parent_error(parent: &str) -> CheckpointError {
    checkpoint_format::error::refusal(
        "record/unknown-parent",
        format!("parent {parent} is not in this store"),
        JsonObject::from([("parent", JsonValue::from(parent))]),
    )
}

fn json_invalid_utf8() -> CheckpointError {
    checkpoint_format::error::refusal(
        "json/invalid-utf8",
        "input is not valid UTF-8",
        JsonObject::new(),
    )
}

#[cfg(test)]
#[path = "record/tests.rs"]
mod tests;
