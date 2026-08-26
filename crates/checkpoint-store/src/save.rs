//! The save prefix — the Gate-2 slice of `CheckpointStore.checkpoint`
//! (`src/store.mjs:162-235`): lane manifests published → record written.
//! Head movement, rescue heads and the journal are Gate 3 and stay
//! UNREACHABLE here (GATE2-INTERFACES.md, "Save ordering law").
//!
//! Seams sit at the exact store.mjs analogs:
//! - `save:manifests-written-record-unwritten` after every manifest is in
//!   the CAS, before the record write (`store.mjs:186`);
//! - `save:record-written-head-unmoved` immediately after the record's
//!   durable write (`store.mjs:197`).
//!
//! Receipts are lightweight data (GATE2-INTERFACES.md §Plans and receipts
//! posture): the verified record plus the record-facing lane entries.

use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::lanes::LaneRegistryReader;
use checkpoint_history::records::RecordStoreReader;

// `crash_point` here is crate::verbs::crash_point: it delegates to
// crate::seam::crash_point for names that lane has registered and runs the
// identical local protocol for the verb-owned names pending registration.

use crate::manifest::{write_manifest, LaneSpec};
use crate::publish::Publisher;
use crate::record::{flatten, MintArgs, RecordWriter};

/// Everything `checkpoint({lanes, ts, parent})` carries in the Gate-2 prefix.
/// `parent` is an explicit id: head lookup is Gate-3 scope, so the caller
/// names the parent directly (None = root save).
pub struct SaveArgs<'a> {
    pub lanes: Vec<(String, JsonValue)>,
    pub producer_app: &'a str,
    pub producer_version: &'a str,
    pub ts: &'a str,
    pub parent: Option<&'a str>,
}

impl<'a> SaveArgs<'a> {
    /// A root save of `lanes` at `ts` by the default producer.
    pub fn new(lanes: Vec<(String, JsonValue)>, ts: &'a str) -> Self {
        SaveArgs {
            lanes,
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
        }
    }
}

/// The save-prefix receipt: `{record, entries}`.
#[derive(Debug, Clone)]
pub struct SaveReceipt {
    /// The minted record as stored (verified decode of the written bytes).
    pub record: CheckpointRecord,
    /// Whether THIS call wrote the record (`false` = identical content was
    /// already stored; the existing read came back).
    pub created: bool,
    /// Lane name → `{codec_version, manifest_hash}`, insertion order.
    pub entries: JsonObject,
}

/// Publish lane manifests then mint the record (`store.mjs:178-198`,
/// minus everything past the record write).
///
/// THE SAVE IS A WRITE: it runs under the real cross-platform store lock
/// ([`crate::lock`]) — the in-process `writer_guard` stand-in is RETIRED
/// (Gate 3). The lock wraps the whole prefix and releases through inner
/// refusals, exactly like the JS verb's `withLock`.
pub fn save_prefix(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    args: &SaveArgs<'_>,
) -> Result<SaveReceipt, CheckpointError> {
    crate::lock::with_lock(publisher.paths().root.as_path(), "checkpoint", |_lock| {
        save_prefix_locked(publisher, project_id, root_id, args)
    })
}

fn save_prefix_locked(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    args: &SaveArgs<'_>,
) -> Result<SaveReceipt, CheckpointError> {
    let registry = LaneRegistryReader::engine_lanes();
    let reader = RecordStoreReader::new(&publisher.paths().records_dir);

    // The parent record is read BEFORE anything is published (store.mjs:177):
    // a bad parent refuses before the first manifest lands.
    let parent_record = match args.parent {
        Some(parent) => {
            let parent_id = RecordId::new(parent)?;
            Some(reader.read(&parent_id).map_err(flatten)?)
        }
        None => None,
    };

    let mut captured = JsonObject::new();
    for (name, payload) in &args.lanes {
        // writeManifest resolves the lane through the registry: an unknown
        // name refuses `lane/unknown`, and the codec version is the
        // REGISTERED one — callers never supply it (`lanes.mjs:99-108`).
        let lane = registry.get(name).map_err(flatten)?;
        let spec = LaneSpec {
            name: lane.name.to_string(),
            codec_version: lane.codec_version,
        };
        let publication = write_manifest(publisher, &spec, payload)?;
        captured.set(name, JsonValue::Object(publication.entry));
    }

    crash_point("save:manifests-written-record-unwritten");

    // carryLanesForward (lanes.mjs:187-194): unknown or newer-codec parent
    // lanes ride along verbatim; captured entries overlay them.
    let lanes = carry_lanes_forward(
        parent_record.as_ref().and_then(|record| record.lanes()),
        &captured,
        &registry,
    );

    let writer = RecordWriter::new(publisher);
    let minted = writer.mint(&MintArgs {
        project_id,
        root_id,
        producer_app: args.producer_app,
        producer_version: args.producer_version,
        ts: args.ts,
        parents: args.parent.iter().map(|p| p.to_string()).collect(),
        timeline_id: None,
        lanes,
    })?;

    crash_point("save:record-written-head-unmoved");

    Ok(SaveReceipt {
        record: minted.record,
        created: minted.created,
        entries: captured,
    })
}

/// `carryLanesForward` (`src/lanes.mjs:187-194`). A parent lane entry is
/// preserved iff this engine does not know the lane OR its codec_version is
/// newer than the registered one. Comparison is the Int-only fast path of
/// the JS `>` (entries written by engines always carry integer versions; a
/// non-integer version compares false in JS and is not preserved here).
fn carry_lanes_forward(
    parent_lanes: Option<&JsonObject>,
    captured: &JsonObject,
    registry: &LaneRegistryReader,
) -> JsonObject {
    let mut carried = JsonObject::new();
    if let Some(parent_lanes) = parent_lanes {
        for (name, entry) in parent_lanes.iter() {
            let speaks = registry.get(name).ok().map(|lane| lane.codec_version);
            let preserve = match speaks {
                None => true, // unknown lane: preserved untouched
                Some(speaks) => {
                    // entry.codec_version > registry.get(name).codec_version
                    matches!(
                        entry
                            .as_object()
                            .and_then(|entry| entry.get("codec_version"))
                            .and_then(JsonValue::as_int),
                        Some(wrote) if wrote > speaks
                    )
                }
            };
            if preserve {
                carried.set(name, entry.clone());
            }
        }
    }
    for (name, entry) in captured.iter() {
        carried.set(name, entry.clone());
    }
    carried
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::{init_store, InitializedStore};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-store-save-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            TempRoot(path)
        }

        fn path(&self) -> &PathBuf {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const FIXED_MS: u64 = 1_787_000_000_000;

    fn open(root: &Path) -> InitializedStore {
        init_store(root, "proj", "root", || FIXED_MS).unwrap().store
    }

    fn files_payload() -> JsonValue {
        JsonValue::Object(JsonObject::from([(
            "entries",
            JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from("a.txt")),
                ("digest", JsonValue::from("deadbeef")),
            ]))]),
        )]))
    }

    /// Full prefix on a fresh store: two manifests in the CAS, one record
    /// carrying their entries, receipt fields consistent with disk.
    #[test]
    fn save_prefix_publishes_manifests_then_the_record() {
        let root = TempRoot::new("happy");
        let store = open(root.path());
        let publisher = store.publisher();
        let receipt = save_prefix(
            publisher,
            "proj",
            "root",
            &SaveArgs::new(
                vec![
                    ("files".into(), files_payload()),
                    ("state".into(), JsonValue::Null),
                ],
                "2026-08-17T20:53:20.000Z",
            ),
        )
        .unwrap();

        assert!(receipt.created);
        // Entries face the record exactly as lanes.mjs pins them.
        assert_eq!(receipt.entries.len(), 2);
        for (name, entry) in receipt.entries.iter() {
            let entry = entry.as_object().unwrap();
            assert!(matches!(
                entry.get("codec_version"),
                Some(&JsonValue::Int(1))
            ));
            let hash = entry
                .get("manifest_hash")
                .and_then(JsonValue::as_str)
                .unwrap();
            // Each manifest blob really sits in the CAS at that address.
            let path = root.path().join(format!("objects/{}/{}", &hash[..2], hash));
            assert!(path.is_file(), "manifest for {name} missing from CAS");
        }
        // The record's lanes equal the captured entries.
        assert_eq!(receipt.record.lanes(), Some(&receipt.entries));

        // Parent chain: no parent, so parents is [].
        assert_eq!(receipt.record.parents(), Some(&[][..]));
        assert_eq!(receipt.record.project_id(), Some("proj"));
    }

    /// Second save with a DIFFERENT payload parents onto the first via the
    /// explicit parent argument, and the unknown-lane carry-forward rides
    /// verbatim through the child record.
    #[test]
    fn explicit_parent_and_lane_carry_forward() {
        let root = TempRoot::new("carry");
        let store = open(root.path());
        let publisher = store.publisher();
        let first = save_prefix(
            publisher,
            "proj",
            "root",
            &SaveArgs::new(vec![("files".into(), files_payload())], "t1"),
        )
        .unwrap();

        // Forge a parent-side future-lane entry by hand-editing nothing:
        // instead simulate the carry logic directly — a parent whose lanes
        // contain an engine-known lane plus an unknown one. We build the
        // second save against the REAL first record (known lanes only), and
        // unit-check the carry predicate below with synthetic values.
        let second = save_prefix(
            publisher,
            "proj",
            "root",
            &SaveArgs {
                lanes: vec![("state".into(), JsonValue::Int(7))],
                producer_app: "checkpoint",
                producer_version: "0.0.0",
                ts: "t2",
                parent: Some(first.record.id().as_str()),
            },
        )
        .unwrap();

        let lanes = second.record.lanes().unwrap();
        // state captured now…
        assert!(lanes.contains_key("state"));
        // …and files is GONE: carryLanesForward preserves only unknown or
        // newer-codec parent lanes; a known same-version lane that this save
        // did not recapture is dropped, exactly like `{...carried,
        // ...capturedLanes}` with carried lacking it (lanes.mjs:187-194).
        assert!(!lanes.contains_key("files"));
        assert_eq!(
            second.record.parents(),
            Some(&[JsonValue::from(first.record.id().as_str())][..])
        );

        // Carry predicate matrix, driven directly (lanes.mjs:189-193):
        // unknown lanes preserved; newer codec preserved; stale codec
        // superseded by the capture.
        let registry = LaneRegistryReader::engine_lanes();
        let mut parent_lanes = JsonObject::new();
        parent_lanes.set(
            "future",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(9)),
                ("manifest_hash", JsonValue::from("f".repeat(64))),
            ])),
        );
        parent_lanes.set(
            "files",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(5)), // newer than registered 1
                ("manifest_hash", JsonValue::from("a".repeat(64))),
            ])),
        );
        parent_lanes.set(
            "state",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(1)), // stale vs capture
                ("manifest_hash", JsonValue::from("b".repeat(64))),
            ])),
        );
        let mut captured = JsonObject::new();
        captured.set(
            "state",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(1)),
                ("manifest_hash", JsonValue::from("c".repeat(64))),
            ])),
        );
        let carried = carry_lanes_forward(Some(&parent_lanes), &captured, &registry);
        assert_eq!(
            carried.get("future"),
            parent_lanes.get("future"),
            "unknown lane rides verbatim"
        );
        assert_eq!(
            carried.get("files"),
            parent_lanes.get("files"),
            "newer-codec known lane rides verbatim"
        );
        assert_eq!(
            carried.get("state"),
            captured.get("state"),
            "stale known lane is superseded by the capture"
        );
        // An empty capture keeps only the carried entries.
        let carried_empty = carry_lanes_forward(Some(&parent_lanes), &JsonObject::new(), &registry);
        assert!(carried_empty.contains_key("future"));
        assert!(carried_empty.contains_key("files"));
        assert!(!carried_empty.contains_key("state"));
    }

    /// Unknown lane refusal from the registry gate. With the unknown lane
    /// FIRST nothing lands; JS parity also means a refusal MID-LOOP leaves
    /// earlier manifests already published (unreferenced CAS blobs) — both
    /// facts pinned here, never papered over.
    #[test]
    fn unknown_lane_refusal_and_mid_loop_partial_publication() {
        let root = TempRoot::new("unknown-lane-first");
        let store = open(root.path());
        let err = save_prefix(
            store.publisher(),
            "proj",
            "root",
            &SaveArgs::new(
                vec![
                    ("mystery".into(), JsonValue::Null),
                    ("files".into(), files_payload()),
                ],
                "t",
            ),
        )
        .unwrap_err();
        assert_eq!(err.code, "lane/unknown");
        assert_eq!(err.message, "this engine does not know the mystery lane");
        // Nothing was published: no objects, no records.
        let objects_empty = std::fs::read_dir(root.path().join("objects"))
            .unwrap()
            .next()
            .is_none();
        assert!(objects_empty);

        // Mid-loop: files first, then the refusal — files' manifest stays
        // published exactly as the JS loop leaves it (store.mjs:178-185).
        let root = TempRoot::new("unknown-lane-mid");
        let store = open(root.path());
        let err = save_prefix(
            store.publisher(),
            "proj",
            "root",
            &SaveArgs::new(
                vec![
                    ("files".into(), files_payload()),
                    ("mystery".into(), JsonValue::Null),
                ],
                "t",
            ),
        )
        .unwrap_err();
        assert_eq!(err.code, "lane/unknown");
        let published = std::fs::read_dir(root.path().join("objects"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .flat_map(|entry| std::fs::read_dir(entry.path()))
            .count();
        assert_eq!(published, 1, "the first manifest remains in the CAS");
    }

    /// A bad parent refuses BEFORE any manifest is published (store.mjs:177
    /// ordering: parentRecord read precedes the manifest loop).
    #[test]
    fn missing_parent_refuses_before_manifests() {
        let root = TempRoot::new("bad-parent");
        let store = open(root.path());
        let err = save_prefix(
            store.publisher(),
            "proj",
            "root",
            &SaveArgs {
                lanes: vec![("files".into(), files_payload())],
                producer_app: "checkpoint",
                producer_version: "0.0.0",
                ts: "t",
                parent: Some(&"a".repeat(64)),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "record/missing");
        let objects_empty = std::fs::read_dir(root.path().join("objects"))
            .unwrap()
            .next()
            .is_none();
        assert!(objects_empty);
    }
}

// ===========================================================================
// Full save journey (Gate 2 Wave 2) — FILES + ENV + STATE captured and
// sealed, then published through the Gate-2 save prefix. See
// rust-campaign/GATE2-WAVE2-INTERFACES.md §Full save journey pins.
// Heads/journal stay unreachable; receipts are lightweight data.
// ===========================================================================

use checkpoint_capture::payload::{capture_files, CaptureOutcome, CaptureRequest};
use checkpoint_capture::state::capture_floor_cursors;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_integrity::envelope::KeyProvider;

use crate::lane_env::{no_env_key_refusal, EnvCaptureSpec};

/// A publishing `CaptureSink`: every captured file's bytes flow to the CAS
/// exactly once (single pass; no whole-capture buffering).
struct PublishingSink<'a> {
    publisher: &'a Publisher,
}

impl<'a> checkpoint_capture::payload::CaptureSink for PublishingSink<'a> {
    fn blob(&mut self, bytes: &[u8]) -> Result<String, CheckpointError> {
        Ok(self
            .publisher
            .publish_bytes("files", bytes)?
            .hash
            .into_string())
    }
}

/// A no-op race probe: production captures observe nothing between
/// observation rounds (the stability protocol itself does the detecting).
struct NoProbe;

impl checkpoint_capture::stable_read::RaceProbe for NoProbe {}

/// The FILES leg's caller controls.
pub struct FilesJourneySpec {
    /// The live project root path (observed through rooted authority;
    /// OBSERVED only — the diff lane never writes, and capture publishes
    /// blobs only into the disposable store).
    pub root_path: std::path::PathBuf,
    pub request: CaptureRequest,
}

/// The ENV leg's caller controls. `key_provider` absent = the JS CLI's
/// "--env without a key" refusal.
pub struct EnvJourneySpec<'a> {
    pub key_provider: Option<&'a dyn KeyProvider>,
    pub key_id: JsonValue,
    pub key_version: JsonValue,
    pub capture_id: String,
    pub exclude_names: Vec<String>,
    pub exclude_values: Vec<zeroize::Zeroizing<String>>,
    pub providers: Vec<crate::lane_env::EnvProviderSpec>,
}

/// The STATE leg's caller controls: raw floors JSON (shape-validated by the
/// state lane), optional transaction token, optional injected reader.
pub struct StateJourneySpec<'a> {
    pub floors: JsonValue,
    pub transaction: Option<&'a str>,
    pub read_cursor: Option<checkpoint_capture::state::ReadCursor<'a>>,
}

/// Everything one disposable-save journey needs.
pub struct SaveJourney<'a> {
    pub publisher: &'a Publisher,
    pub project_id: &'a str,
    pub root_id: &'a str,
    pub producer_app: &'a str,
    pub producer_version: &'a str,
    /// Injected clock — ISO ms UTC strings, deterministic in tests.
    pub now: &'a dyn Fn() -> String,
    pub files: Option<FilesJourneySpec>,
    pub env: Option<EnvJourneySpec<'a>>,
    pub state: Option<StateJourneySpec<'a>>,
    pub parent: Option<&'a str>,
}

/// The journey receipt: the save-prefix receipt PLUS structured capture
/// notices (FILES special-file skips etc.) for callers to render.
pub struct JourneyReceipt {
    pub save: SaveReceipt,
    pub notices: Vec<Notice>,
}

/// A structured notice (data, never text): code plus rows, mirroring the
/// loud/notice split of the JS emit layer.
#[derive(Debug, Clone)]
pub struct Notice {
    pub code: String,
    pub level: String,
    /// The real count of skipped entries (rows are capped at 8).
    pub total_skipped: usize,
    pub rows: Vec<(String, String)>,
}

/// THE SHARED FILES CAPTURE (adversarial-review Finding 3, P1): the
/// journey's files-lane capture moved here so that every consumer — the full
/// [`save_journey`] AND a prebuilt-lanes caller feeding [`checkpoint`] —
/// performs byte-identical capture into the publisher's CAS through one
/// implementation. Returns the lane name ("files"), the payload, and the
/// structured capture notices.
fn capture_files_into_publisher(
    publisher: &Publisher,
    root_path: &std::path::Path,
    request: &CaptureRequest,
) -> Result<(String, JsonValue, Vec<Notice>), CheckpointError> {
    let root = PlatformRootedDir::open(root_path)?;
    let outcome: CaptureOutcome = capture_files(
        root_path,
        &root,
        // The pinned public signature borrows the request; capture_files
        // owns one. Field-for-field reconstruction preserves byte behavior
        // exactly (the request types are clone-shaped but CaptureRequest is
        // not derive(Clone) in checkpoint-capture).
        CaptureRequest {
            store_root: request.store_root.clone(),
            floor_paths: request.floor_paths.clone(),
            ignore: request.ignore.clone(),
            scope_selectors: request.scope_selectors.clone(),
            root_id: request.root_id.clone(),
            max_file_bytes: request.max_file_bytes,
            budgets: request.budgets,
            captured_at: request.captured_at.clone(),
        },
        &mut PublishingSink { publisher },
        &NoProbe,
    )?;
    let notices = outcome
        .notices
        .into_iter()
        .map(|n| Notice {
            code: n.code.to_string(),
            level: n.level.to_string(),
            total_skipped: n.total_skipped,
            rows: n.rows.into_iter().map(|row| (row.path, row.kind)).collect(),
        })
        .collect();
    Ok(("files".to_string(), outcome.payload, notices))
}

/// The files lane VALUE as the journey pipeline produces it (adversarial-
/// review Finding 3, P1): a caller building prebuilt lanes for the FULL
/// [`checkpoint`] verb passes this straight in as `("files", payload)` and
/// gets byte-identical behavior with every other files capture.
pub fn captured_files_lane(
    publisher: &Publisher,
    root_path: &std::path::Path,
    request: &CaptureRequest,
) -> Result<JsonValue, CheckpointError> {
    Ok(capture_files_into_publisher(publisher, root_path, request)?.1)
}

/// The same capture WITH its structured capture notices (Finding 3, P1):
/// callers that render capture skips preserve that rendering without a
/// second walk of the tree.
pub fn captured_files_lane_with_notices(
    publisher: &Publisher,
    root_path: &std::path::Path,
    request: &CaptureRequest,
) -> Result<(JsonValue, Vec<Notice>), CheckpointError> {
    let (_, payload, notices) = capture_files_into_publisher(publisher, root_path, request)?;
    Ok((payload, notices))
}

impl<'a> SaveJourney<'a> {
    fn capture_files_lane(
        &self,
        spec: FilesJourneySpec,
    ) -> Result<(String, JsonValue, Vec<Notice>), CheckpointError> {
        capture_files_into_publisher(self.publisher, &spec.root_path, &spec.request)
    }
}

/// Run one full disposable-save journey: capture FILES (+ENV+STATE when
/// requested), publish every lane's manifest, carry parent lanes forward,
/// mint the record. The Gate-2 prefix of `checkpoint()` — nothing after the
/// record write (heads/journal are Gate 3; GATE2-INTERFACES.md).
pub fn save_journey(journey: &mut SaveJourney<'_>) -> Result<JourneyReceipt, CheckpointError> {
    let mut lanes: Vec<(String, JsonValue)> = Vec::new();
    let mut notices: Vec<Notice> = Vec::new();

    // =====================================================================
    // PREFLIGHT — everything that can refuse does so BEFORE any capture or
    // CAS publication (REVISION 6; review finding 2). The frozen engine's
    // observable order is: ENV key check, STATE list validation, parent
    // resolution, then capture, then checkpoint publication.
    // =====================================================================

    // P1. ENV key availability — the JS CLI refuses "--env without a key"
    //     before any capture runs (bin/checkpoint.mjs:653-656).
    if let Some(env) = journey.env.as_ref() {
        if env.key_provider.is_none() {
            return Err(no_env_key_refusal());
        }
    }

    // P2. STATE floor-list validation — planFloorCapture validates the WHOLE
    //     declaration before anything reads or publishes. The validated set
    //     also feeds the FILES boundary derivation below.
    let state_plan = match journey.state.as_ref() {
        Some(state) => Some(checkpoint_capture::state::plan_floor_capture(
            &state.floors,
            Some(journey.publisher.paths().root.as_path()),
        )?),
        None => None,
    };

    // P3. Explicit-parent validity — store.checkpoint() resolves the parent
    //     before writing manifests (store.mjs:177); a bad parent must not
    //     leave capture blobs behind either, so it resolves HERE.
    let reader = RecordStoreReader::new(&journey.publisher.paths().records_dir);
    if let Some(parent) = journey.parent {
        let parent_id = RecordId::new(parent)?;
        reader.read(&parent_id).map_err(flatten)?;
    }

    // =====================================================================
    // CAPTURE — in the frozen CLI's observable order.
    // =====================================================================

    // C1. ENV capture and sealing.
    if let Some(env) = journey.env.take() {
        let spec = EnvCaptureSpec {
            // Preflight P1 guarantees presence.
            key_provider: env.key_provider.expect("preflighted"),
            key_id: env.key_id,
            key_version: env.key_version,
            capture_id: env.capture_id,
            captured_at: (journey.now)(),
            exclude_names: env.exclude_names,
            exclude_values: env.exclude_values,
            providers: env.providers,
        };
        lanes.push(("env".to_string(), crate::lane_env::capture_env(&spec)?));
    }

    // C2. FILES capture with DERIVED FLOOR BOUNDARIES (REVISION 6; review
    //     finding 1): every declared floor lexically inside the project root
    //     becomes a protected boundary so its BYTES can never enter the
    //     FILES manifest or the CAS — floors are represented by STATE
    //     cursors, never restored as ordinary files.
    let mut files_spec = journey.files.take();
    if let (Some(spec), Some(plan)) = (&mut files_spec, &state_plan) {
        // Derive floor boundaries: every declared floor lexically inside the
        // project root becomes a protected boundary so its BYTES can never
        // enter the FILES manifest or the CAS.
        let root = checkpoint_capture::walk::lexical_resolve(&spec.root_path);
        for floor in plan {
            let candidate = std::path::Path::new(&floor.path);
            if checkpoint_capture::walk::lexical_resolve(candidate).starts_with(&root) {
                spec.request.floor_paths.push(candidate.to_path_buf());
            }
        }
    }
    if let Some(spec) = files_spec {
        let (name, payload, file_notices) = journey.capture_files_lane(spec)?;
        lanes.push((name, payload));
        notices.extend(file_notices);
    }

    // C3. STATE cursor observation — AFTER the FILES walk, exactly like the
    //     frozen flow reads cursors around the tree scan. The list was fully
    //     validated in preflight P2, so this cannot refuse mid-capture on
    //     shape.
    if let Some(state) = journey.state.take() {
        let payload = capture_floor_cursors(
            &state.floors,
            Some(journey.publisher.paths().root.as_path()),
            state.transaction,
            journey.now,
            state.read_cursor,
        )?;
        lanes.push(("state".to_string(), payload));
    }

    // C4. Publication through the hardened prefix (manifests -> record).
    let args = SaveArgs {
        lanes,
        producer_app: journey.producer_app,
        producer_version: journey.producer_version,
        ts: &(journey.now)(),
        parent: journey.parent,
    };
    let save = save_prefix(
        journey.publisher,
        journey.project_id,
        journey.root_id,
        &args,
    )?;
    Ok(JourneyReceipt { save, notices })
}

// ===========================================================================
// Gate 3 — the FULL checkpoint verb (G3-OPS lane). Extends the prefix above
// to store.mjs:162-242 parity: displaced-tip rescue on a rewound head, head
// create-or-move, current-head fallback, journal command row.
// ===========================================================================

use checkpoint_format::error::refusal;
use checkpoint_history::heads::HeadStoreReader;

use crate::heads::{CreateOptions, HeadStore, MoveOptions, DEFAULT_HEAD_NAME};
use crate::journal::CommandJournal;
use crate::verbs::{
    append_command, crash_point, displaced_tip, head_state, lock_notice_rows, rescue_head_name,
    VerbClock, REWIND_CONFIRM_LIMIT,
};

/// Arguments of [`checkpoint`] — the destructured JS
/// `checkpoint({lanes, head, parent, promote, ts})`.
pub struct CheckpointArgs<'a> {
    pub lanes: Vec<(String, JsonValue)>,
    pub producer_app: &'a str,
    pub producer_version: &'a str,
    pub ts: &'a str,
    /// Explicit parent id; `None` derives from the head's current tip (the
    /// JS distinguishes `undefined` from `null`; this port treats `None` as
    /// `undefined` — divergence noted in the module doc).
    pub parent: Option<&'a str>,
    /// Target head name; `None` = current head or the default `"main"`.
    pub head: Option<&'a str>,
    pub promote: bool,
}

impl<'a> CheckpointArgs<'a> {
    /// A plain save of `lanes` at `ts` on the caller's current head.
    pub fn new(lanes: Vec<(String, JsonValue)>, ts: &'a str) -> Self {
        CheckpointArgs {
            lanes,
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            head: None,
            promote: false,
        }
    }
}

/// The full-checkpoint receipt — exactly the JS return shape (:240):
/// `{record, head, rescue_head, displaced_tip, notices}`. Notices carry the
/// held-lock rows plus the loud rewound-save notice when one fired (the JS
/// `captureProvenance` reuse notices are unwired in this slice).
#[derive(Debug, Clone)]
pub struct CheckpointReceipt {
    pub record: CheckpointRecord,
    pub head: JsonObject,
    pub rescue_head: Option<String>,
    pub displaced_tip: Option<String>,
    pub notices: Vec<JsonObject>,
}

/// The FULL `checkpoint` verb (`store.mjs:162-242`) under the real store
/// lock (`command: "checkpoint"`).
///
/// Order is the safety property and is pinned:
/// 1. resolve + name-gate the target head; read its prior state;
/// 2. detect a displaced tip ([`displaced_tip`]) and mint the rescue NAME;
/// 3. snapshot BOTH heads BEFORE anything moves;
/// 4. manifests → record (the hardened prefix above, same seams);
/// 5. create the rescue HEAD at the displaced tip — before the move;
/// 6. create-or-move the head, optional promotion, setCurrent fallback;
/// 7. seam, then the journal command row carrying both snapshots.
pub fn checkpoint<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
) -> Result<CheckpointReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    crate::lock::with_lock(&root, "checkpoint", |lock| {
        // Lock notices lead the receipt's notice list, exactly like the JS
        // `[...lock.notices, ...reuseNotices, ...displacedNotices]`.
        let mut receipt = checkpoint_locked(publisher, project_id, root_id, now.clone(), args)?;
        let mut notices = lock_notice_rows(lock);
        notices.append(&mut receipt.notices);
        receipt.notices = notices;
        Ok(receipt)
    })
}

fn checkpoint_locked<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
) -> Result<CheckpointReceipt, CheckpointError> {
    let paths = publisher.paths();
    let heads = HeadStore::new(publisher).with_now_epoch_ms(now.clone());
    let heads_reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let records = RecordStoreReader::new(&paths.records_dir);

    // assertHeadName(head ?? (await heads.current()) ?? DEFAULT_HEAD)
    let chosen = match args.head {
        Some(explicit) => explicit.to_string(),
        None => match heads.current()? {
            Some(current) => current,
            None => DEFAULT_HEAD_NAME.to_string(),
        },
    };
    // The name gate runs here even though every head-store entry re-gates:
    // an invalid name refuses before ANY read or write (store.mjs:163).
    checkpoint_format::heads::head_filename(&chosen)?;

    let head_exists = heads.exists(&chosen)?;
    let head_before: Option<JsonObject> = if head_exists {
        let value = heads_reader.read(&chosen).map_err(flatten)?;
        Some(value.as_object().cloned().ok_or_else(|| {
            refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::new(),
            )
        })?)
    } else {
        None
    };

    // SAVING ON A REWOUND HEAD IS AN OVERWRITE (Jimmy, ratified): same act
    // as the explicit verb, so the same rescue name from the same rules.
    let displaced = match &head_before {
        Some(before) => displaced_tip(&chosen, before, &records, &heads_reader)?,
        None => None,
    };
    let rescue = match &displaced {
        Some(_) => Some(rescue_head_name(&heads, &chosen, now.clone())?),
        None => None,
    };

    // The snapshot must carry BOTH effects — rescue mint AND move — or undo
    // restores half of them (store.mjs:173-176).
    let mut snapshot_names: Vec<&str> = vec![&chosen];
    let rescue_slot = rescue.as_deref();
    if let Some(rescue_name) = rescue_slot {
        snapshot_names.push(rescue_name);
    }
    let before = head_state(&heads_reader, &heads, &snapshot_names)?;

    // Parent: explicit argument wins, else the existing head's tip, else a
    // root save (store.mjs:177).
    let parent_id: Option<String> = match args.parent {
        Some(parent) => Some(parent.to_string()),
        None => head_before
            .as_ref()
            .and_then(|head| head.get("checkpoint_id"))
            .and_then(JsonValue::as_str)
            .map(str::to_string),
    };

    // Manifests → record through the hardened prefix (identical seams).
    let save = save_prefix_locked(
        publisher,
        project_id,
        root_id,
        &SaveArgs {
            lanes: args.lanes.clone(),
            producer_app: args.producer_app,
            producer_version: args.producer_version,
            ts: args.ts,
            parent: parent_id.as_deref(),
        },
    )?;
    let record = save.record;
    let record_id = record.id().as_str().to_string();

    // Mint the rescue BEFORE the head moves (store.mjs:203-221): a crash in
    // the window between them leaves the displaced line NAMED and the save
    // simply not taken — the safe direction.
    let mut notices = Vec::new();
    if let (Some(displaced_id), Some(rescue_name)) = (&displaced, &rescue) {
        let losing = records
            .traverse(displaced_id, Some(REWIND_CONFIRM_LIMIT))
            .map_err(flatten)?;
        heads.create(
            rescue_name,
            displaced_id,
            &CreateOptions {
                promoted: false,
                forked_from: Some(&chosen),
            },
        )?;
        crash_point("rewound-save:rescue-created-head-unmoved");

        let preserved = losing.entries.len();
        let plural = if preserved == 1 { "" } else { "s" };
        let serial = record.short_serial().unwrap_or_default();
        let mut notice = JsonObject::new();
        notice.set("level", JsonValue::from("loud"));
        notice.set("code", JsonValue::from("head/rewound-save-overwrites"));
        notice.set(
            "message",
            JsonValue::from(format!(
                "Saving on a rewound {} is an OVERWRITE: the displaced line's {} checkpoint{} \
                 stay reachable via fork \"{}\", kept until you delete that head. {} now points \
                 at {}. Fork the earlier checkpoint first if you meant to keep both lines.",
                chosen, preserved, plural, rescue_name, chosen, serial
            )),
        );
        notices.push(notice);
    }

    // Head create-or-move, optional promotion, current-head fallback.
    let head_json = if head_exists {
        heads.move_head(
            &chosen,
            &record_id,
            &MoveOptions {
                reason: "checkpoint",
            },
        )?
    } else {
        heads.create(&chosen, &record_id, &CreateOptions::default())?
    };
    if args.promote {
        heads.set_promoted(&chosen, true)?;
    }
    if heads.current()?.is_none() {
        heads.set_current(&chosen)?;
    }

    crash_point("save:head-moved-journal-unwritten");

    let forward = head_state(&heads_reader, &heads, &snapshot_names)?;
    let summary = format!(
        "checkpoint {} on \"{}\"",
        record.short_serial().unwrap_or_default(),
        chosen
    );
    append_command(
        &CommandJournal::new(&paths.root).with_now_epoch_ms(now),
        "checkpoint",
        summary,
        before,
        forward,
    )?;

    Ok(CheckpointReceipt {
        record,
        head: head_json,
        rescue_head: rescue,
        displaced_tip: displaced,
        notices,
    })
}
