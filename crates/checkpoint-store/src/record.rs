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
    match err {
        checkpoint_history::error::Error::Checkpoint(err) => err,
        checkpoint_history::error::Error::Io(err) => {
            CheckpointError::io(err, "store read", JsonObject::new())
        }
    }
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
            lanes: JsonObject::new(),
        }
    }

    /// The canonical draft WITHOUT derived keys — exactly the object
    /// `computeId` hashes (`src/records.mjs:264-276`).
    pub(crate) fn draft(&self, timeline: &str) -> JsonObject {
        JsonObject::from([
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
        ])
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
mod tests {
    use super::*;
    use checkpoint_format::{hash_canonical, sha256_hex};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-store-record-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(path.join("records")).unwrap();
            TempRoot(path)
        }

        fn publisher(&self) -> Publisher {
            Publisher::open(&self.0).unwrap()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The persisted-bytes claim, independently computed: the minted id is
    /// sha256 over a HAND-WRITTEN canonical form of the draft (keys sorted,
    /// compact separators) — not over anything this crate produced.
    #[test]
    fn id_matches_an_independently_written_canonical_form() {
        let root = TempRoot::new("canonical-id");
        let publisher = root.publisher();
        let writer = RecordWriter::new(&publisher);
        let args = MintArgs {
            project_id: "p",
            root_id: "r",
            producer_app: "t",
            producer_version: "1",
            ts: "2026-08-20T00:00:00.000Z",
            parents: Vec::new(),
            timeline_id: None,
            lanes: JsonObject::new(),
        };
        let minted = writer.mint(&args).unwrap();
        // UTF-16 key sort: "producer" < "project_id" ('d' < 'j' at index 3).
        let expected_canonical = concat!(
            r#"{"lanes":{},"parents":[],"producer":{"app":"t","version":"1"},"#,
            r#""project_id":"p","root_id":"r","schema_version":"1.0","#,
            r#""timeline_id":"default","ts":"2026-08-20T00:00:00.000Z"}"#
        );
        assert_eq!(
            minted.record.id().as_str(),
            sha256_hex(expected_canonical.as_bytes())
        );
        // Persisted bytes are the canonical whole record, filed under the id.
        let minted_id = minted.record.id();
        let path = root.0.join(format!(
            "records/{}/{}.json",
            &minted_id.as_str()[..2],
            minted_id.as_str()
        ));
        let on_disk = std::fs::read_to_string(path).unwrap();
        let decoded = decode_record(&on_disk).unwrap();
        assert_eq!(decoded.id().as_str(), minted.record.id().as_str());
        assert_eq!(
            decoded.short_serial(),
            Some(&minted.record.id().as_str()[..8])
        );
    }

    /// Integrity = hash over the record MINUS ["integrity"] — i.e. including
    /// id and short_serial (computeIntegrity).
    #[test]
    fn integrity_covers_the_derived_keys() {
        let root = TempRoot::new("integrity");
        let publisher = root.publisher();
        let writer = RecordWriter::new(&publisher);
        let minted = writer.mint(&MintArgs::new("p", "r", "t0")).unwrap();
        let without = checkpoint_format::omit(minted.record.value(), &["integrity"]);
        assert_eq!(
            minted
                .record
                .value()
                .get("integrity")
                .unwrap()
                .as_str()
                .unwrap(),
            hash_canonical(&JsonValue::Object(without))
                .unwrap()
                .as_str()
        );
    }

    #[test]
    fn double_mint_is_idempotent_and_returns_the_existing_read() {
        let root = TempRoot::new("idempotent");
        let publisher = root.publisher();
        let writer = RecordWriter::new(&publisher);
        let first = writer.mint(&MintArgs::new("p", "r", "same-ts")).unwrap();
        assert!(first.created);
        let second = writer.mint(&MintArgs::new("p", "r", "same-ts")).unwrap();
        assert!(!second.created);
        assert_eq!(second.record.id().as_str(), first.record.id().as_str());
        // Still exactly one file in the shard.
        let first_id = first.record.id();
        let shard = root.0.join("records").join(&first_id.as_str()[..2]);
        assert_eq!(std::fs::read_dir(shard).unwrap().count(), 1);
    }

    #[test]
    fn refusals_carry_the_exact_js_codes() {
        let root = TempRoot::new("refusals");
        let publisher = root.publisher();
        let writer = RecordWriter::new(&publisher);

        let err = writer
            .mint(&MintArgs {
                timeline_id: Some("feature-x"),
                ..MintArgs::new("p", "r", "t")
            })
            .unwrap_err();
        assert_eq!(err.code, "record/timeline-reserved");
        assert_eq!(
            err.message,
            r#"timeline_id is reserved in v1 and must be "default"; got "feature-x""#
        );

        let err = writer
            .mint(&MintArgs {
                parents: vec!["a".repeat(64), "b".repeat(64)],
                ..MintArgs::new("p", "r", "t")
            })
            .unwrap_err();
        assert_eq!(err.code, "record/multi-parent-unsupported");

        let missing = "c".repeat(64);
        let err = writer
            .mint(&MintArgs {
                parents: vec![missing.clone()],
                ..MintArgs::new("p", "r", "t")
            })
            .unwrap_err();
        assert_eq!(err.code, "record/unknown-parent");
        assert!(err.message.contains(&missing));
    }

    /// Short serial starts at 8 hex chars when no sibling competes…
    #[test]
    fn lone_record_gets_an_eight_char_serial() {
        let root = TempRoot::new("serial8");
        let publisher = root.publisher();
        let writer = RecordWriter::new(&publisher);
        let minted = writer.mint(&MintArgs::new("p", "r", "only")).unwrap();
        assert_eq!(
            minted.record.short_serial().unwrap(),
            &minted.record.id().as_str()[..8]
        );
    }

    /// …and extends while colliding among SAME-SHARD siblings. Two ids
    /// sharing an 8-hex prefix are manufactured by seeding ts strings until a
    /// birthday collision lands in one bucket (~2^16 drafts expected; each is
    /// one tiny canonical hash).
    #[test]
    fn serial_extends_on_a_shard_prefix_collision() {
        let root = TempRoot::new("serial-collision");
        let publisher = root.publisher();
        let writer = RecordWriter::new(&publisher);

        // Harvest two ts seeds whose draft ids share their first 8 hex chars.
        let mut buckets: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut seed_a = String::new();
        let mut seed_b = String::new();
        for n in 0..500_000u32 {
            let seed = format!("collision-seed-{n}");
            let draft = MintArgs {
                ts: &seed,
                ..MintArgs::new("p", "r", "unused")
            }
            .draft("default");
            let id = compute_id(&draft).unwrap().into_string();
            let prefix = id[..8].to_string();
            if let Some(prev) = buckets.insert(prefix.clone(), seed.clone()) {
                seed_a = prev;
                seed_b = seed;
                break;
            }
        }
        assert!(
            !seed_b.is_empty(),
            "no 8-hex prefix collision found in budget"
        );

        let first = writer
            .mint(&MintArgs {
                ts: &seed_a,
                ..MintArgs::new("p", "r", "x")
            })
            .unwrap();
        assert_eq!(first.record.short_serial().unwrap().len(), 8); // alone so far
        let second = writer
            .mint(&MintArgs {
                ts: &seed_b,
                ..MintArgs::new("p", "r", "y")
            })
            .unwrap();

        let id_a_owned = first.record.id();
        let id_b_owned = second.record.id();
        let id_a = id_a_owned.as_str();
        let id_b = id_b_owned.as_str();
        assert_ne!(id_a, id_b);
        assert_eq!(
            &id_a[..8],
            &id_b[..8],
            "seeds must collide on the shard prefix"
        );

        let serial = second.record.short_serial().unwrap();
        assert!(serial.len() > 8, "serial must extend past 8 on collision");
        assert!(id_b.starts_with(serial));
        assert!(
            !id_a.starts_with(serial),
            "extended serial must disambiguate"
        );
        // First record's serial is untouched — serials are mint-once data.
        assert_eq!(first.record.short_serial().unwrap(), &id_a[..8]);
    }

    /// BLOCKER-1 COMPLETENESS (records): with the exact option shape the
    /// mint now carries (`expected_content` = sha256 of the staged bytes
    /// under the `record` role), a final-name swap between the promotion
    /// rename and the verification refuses typed — no receipt is ever issued
    /// for attacker bytes at `records/<hh>/<id>.json`.
    #[test]
    fn record_final_name_swapped_between_rename_and_verification_refuses() {
        use std::sync::Mutex;

        let root = TempRoot::new("swap");
        let publisher = root.publisher();

        let bytes = b"record-bytes-swapped";
        let expected_sha256 = sha256_hex(bytes);
        let shard_rel = "records/ab";
        let final_name = "deadbeef.json";

        // The adversary replaces the just-renamed file with attacker bytes,
        // exactly in the rename-to-verification window.
        let final_path = root.0.join(shard_rel).join(final_name);
        let swap = Mutex::new(Some(final_path.clone()));
        let on_boundary = move |name: &str| {
            if name == "save:promoted" {
                let path = swap.lock().unwrap().take().expect("fired twice");
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, b"attacker bytes").unwrap();
            }
        };
        let options = PublishOptions {
            fsync: true,
            on_boundary: Some(&on_boundary),
            on_pre_promote: None,
            expected_content: Some(ContentExpectation {
                sha256_hex: &expected_sha256,
                budget: ByteBudget::RECORD,
            }),
        };

        let err = publisher
            .rooted()
            .stage_named_publication("tmp", "write-probe.tmp", bytes, options)
            .unwrap()
            .promote(shard_rel, final_name, options)
            .unwrap_err();
        assert_eq!(err.code, "fs/promote-unverified", "{err}");
        match err.detail.get("reason") {
            Some(JsonValue::Str(reason)) => {
                assert!(
                    matches!(reason.as_str(), "identity" | "content"),
                    "{reason}"
                );
            }
            other => panic!("no machine-readable reason in {err}: {other:?}"),
        }

        // The attacker's content sits at the name but is NOT certified.
        assert_eq!(std::fs::read(&final_path).unwrap(), b"attacker bytes");
        // Staging accounted: nothing left in tmp/.
        let leftovers: Vec<_> = std::fs::read_dir(root.0.join("tmp"))
            .expect("tmp exists")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}
