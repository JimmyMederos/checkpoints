use checkpoint_format::{CheckpointError, JsonValue, RecordId};
use checkpoint_history::records::RecordStoreReader;

use super::prefix::{save_prefix, SaveArgs, SaveReceipt};
use crate::publish::Publisher;
use crate::record::flatten;

use checkpoint_capture::payload::{capture_files_cached, CaptureOutcome, CaptureRequest};
use checkpoint_capture::state::capture_floor_cursors;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_integrity::envelope::KeyProvider;

use crate::lane_env::{no_env_key_refusal, EnvCaptureSpec};

/// A publishing `CaptureSink`: every captured file's bytes flow to the CAS
/// exactly once (single pass; no whole-capture buffering).
struct PublishingSink<'a, 'b> {
    batch: &'a mut crate::publish::PublishBatch<'b>,
}

impl checkpoint_capture::payload::CaptureSink for PublishingSink<'_, '_> {
    fn blob(&mut self, bytes: &[u8]) -> Result<String, CheckpointError> {
        Ok(self.batch.publish_bytes("files", bytes)?.hash.into_string())
    }

    /// Capture already hashed these exact bytes while it read them; the
    /// batch does not hash them again.
    fn blob_prehashed(
        &mut self,
        bytes: &[u8],
        sha256_hex: &str,
    ) -> Result<String, CheckpointError> {
        Ok(self
            .batch
            .publish_bytes_prehashed("files", bytes, sha256_hex)?
            .hash
            .into_string())
    }

    /// Historical presence hint, retained for the CaptureSink API. Capture
    /// always calls blob_prehashed instead, so dedup verifies existing
    /// content and can repair corruption rather than accepting a size match.
    fn has_blob(&mut self, hash: &str, size: u64) -> bool {
        self.batch.holds(hash, size)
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

/// The ENV leg's caller controls. `key_provider` absent = the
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

/// A structured notice (data, never text): code plus rows, split into
/// loud and quiet notices.
#[derive(Debug, Clone)]
pub struct Notice {
    pub code: String,
    pub level: String,
    /// The real count of skipped entries (rows are capped at 8).
    pub total_skipped: usize,
    pub rows: Vec<(String, String)>,
}

/// Refuse a capture root that is the store (by identity: a link to it, a
/// case variant of its name) or lies inside it (by canonical path: a link
/// into it). Capturing either would publish the store's own files as
/// project data.
fn refuse_root_in_store(
    root: &PlatformRootedDir,
    root_path: &std::path::Path,
    store: &PlatformRootedDir,
    store_path: &std::path::Path,
) -> Result<(), CheckpointError> {
    let store_identity = store.identity();
    // Ancestry is read from the held root handle (`..` opened by the kernel
    // from the directory itself), so it describes the directory the capture
    // walks, not whatever a path names now. Where the backend cannot open a
    // parent by handle (Windows), the paths the two held handles report are
    // compared (by volume GUID, so a volume without a drive letter works). Either
    // answers for the topology as it stands; a program renaming directories
    // with deliberate timing during the save is outside the filesystem model
    // (FS-THREAT-MODEL §1, H169). Any failure to establish the relationship
    // refuses the save.
    let inside = root.identity() == store_identity
        || match root.has_ancestor(store_identity)? {
            Some(inside) => inside,
            None => match (root.held_path()?, store.held_path()?) {
                (Some(root), Some(store)) => root.starts_with(store),
                _ => {
                    let canonical = |path: &std::path::Path| {
                        std::fs::canonicalize(path).map_err(|e| {
                            checkpoint_fs::error::io(e, "resolve", &path.display().to_string())
                        })
                    };
                    canonical(root_path)?.starts_with(canonical(store_path)?)
                }
            },
        };
    if !inside {
        return Ok(());
    }
    Err(checkpoint_format::error::refusal(
        "files/root-inside-store",
        format!(
            "the directory to save, {}, is the store {} or lies inside it; a save never \
             records the store's own files. Nothing was saved. Save the project directory \
             instead (--root <project>).",
            root_path.display(),
            store_path.display()
        ),
        checkpoint_format::JsonObject::from([
            (
                "root",
                checkpoint_format::JsonValue::from(root_path.display().to_string()),
            ),
            (
                "store",
                checkpoint_format::JsonValue::from(store_path.display().to_string()),
            ),
        ]),
    ))
}

/// THE SHARED FILES CAPTURE: the
/// journey's files-lane capture lives here so that every consumer — the full
/// [`save_journey`] AND a prebuilt-lanes caller feeding [`checkpoint`] —
/// performs byte-identical capture into the publisher's CAS through one
/// implementation. Returns the lane name ("files"), the payload, and the
/// structured capture notices.
fn capture_files_into_publisher(
    publisher: &Publisher,
    root_path: &std::path::Path,
    request: &CaptureRequest,
) -> Result<(String, JsonValue, Vec<Notice>), CheckpointError> {
    // Where anyone can mount over a directory (macOS), this authority
    // refuses to cross a mount in every open, the content reads included
    // (`checkpoint_fs::UNPRIVILEGED_MOUNTS`), so a mount that appears after
    // the walk listed the tree is never read through.
    let mut root = PlatformRootedDir::open(root_path)?;
    // The capture never reads the store, however the root or the store is
    // spelled: a root that IS the store, or lies inside it, refuses; below
    // the root, the store's identity is forbidden to every open (the walk
    // skips it as the store; a content read through it refuses).
    let store_identity = publisher.rooted().identity();
    refuse_root_in_store(
        &root,
        root_path,
        publisher.rooted(),
        &publisher.paths().root,
    )?;
    root.forbid_identity(store_identity);
    // The stat cache lives inside the store, keyed by the capture root, and
    // is read and written through the store handle the publisher holds.
    let cache = checkpoint_capture::StatCacheOptions::in_store(
        std::sync::Arc::new(publisher.rooted().try_clone()?),
        &publisher.paths().root,
        &checkpoint_capture::payload::root_identity(root_path),
    );
    // Blobs are published as ONE batch: staged without per-object fsync,
    // then synced/renamed/dir-synced in parallel, all complete BEFORE
    // `with_batch` returns, i.e. before any manifest or record can name them.
    let outcome: CaptureOutcome = publisher.with_batch(|batch| {
        capture_files_cached(
            root_path,
            &root,
            // The pinned public signature borrows the request; capture_files
            // owns one. Field-for-field reconstruction preserves byte
            // behavior exactly (the request types are clone-shaped but
            // CaptureRequest is not derive(Clone) in checkpoint-capture).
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
            &mut PublishingSink { batch },
            &NoProbe,
            Some(&cache),
        )
    })?;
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

/// The files lane VALUE as the journey pipeline produces it: a caller
/// building prebuilt lanes for the FULL
/// `checkpoint` verb passes this straight in as `("files", payload)` and
/// gets byte-identical behavior with every other files capture.
pub fn captured_files_lane(
    publisher: &Publisher,
    root_path: &std::path::Path,
    request: &CaptureRequest,
) -> Result<JsonValue, CheckpointError> {
    Ok(capture_files_into_publisher(publisher, root_path, request)?.1)
}

/// The same capture WITH its structured capture notices:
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
/// mint the record. The prefix of `checkpoint()` — nothing after the
/// record write (heads and journal belong to [`checkpoint`]).
pub fn save_journey(journey: &mut SaveJourney<'_>) -> Result<JourneyReceipt, CheckpointError> {
    let mut lanes: Vec<(String, JsonValue)> = Vec::new();
    let mut notices: Vec<Notice> = Vec::new();

    // =====================================================================
    // PREFLIGHT — everything that can refuse does so BEFORE any capture or
    // CAS publication. The observable order
    // is: ENV key check, STATE list validation, parent
    // resolution, then capture, then checkpoint publication.
    // =====================================================================

    // P1. ENV key availability — "--env without a key" is refused
    //     before any capture runs.
    if let Some(env) = journey.env.as_ref() {
        if env.key_provider.is_none() {
            return Err(no_env_key_refusal());
        }
    }

    // P2. STATE floor-list validation — the plan validates the WHOLE
    //     declaration before anything reads or publishes. The validated set
    //     also feeds the FILES boundary derivation below.
    let state_plan = match journey.state.as_ref() {
        Some(state) => Some(checkpoint_capture::state::plan_floor_capture(
            &state.floors,
            Some(journey.publisher.paths().root.as_path()),
        )?),
        None => None,
    };

    // P3. Explicit-parent validity — the parent is resolved
    //     before writing manifests; a bad parent must not
    //     leave capture blobs behind either, so it resolves HERE.
    let reader = RecordStoreReader::new(&journey.publisher.paths().records_dir);
    if let Some(parent) = journey.parent {
        let parent_id = RecordId::new(parent)?;
        reader.read(&parent_id).map_err(flatten)?;
    }

    // =====================================================================
    // CAPTURE — in the pinned observable order.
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

    // C2. FILES capture with DERIVED FLOOR BOUNDARIES: every declared floor
    //     lexically inside the project root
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
    let files_root = files_spec.as_ref().map(|spec| spec.root_path.clone());
    if let Some(spec) = files_spec {
        let (name, payload, file_notices) = journey.capture_files_lane(spec)?;
        lanes.push((name, payload));
        notices.extend(file_notices);
    }

    // C3. STATE cursor observation — AFTER the FILES walk. The list was fully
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
        source_tree: files_root.as_deref(),
        message: None,
    };
    let save = save_prefix(
        journey.publisher,
        journey.project_id,
        journey.root_id,
        &args,
    )?;
    Ok(JourneyReceipt { save, notices })
}
