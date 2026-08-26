//! The bridge between the store's lane payloads and the restore planner
//! (GATE4-WAVE3-PLAN.md §Shared reconciliation planner).
//!
//! Planning goes THROUGH `checkpoint_reconcile::plan_reconcile`:
//! `TreeManifest::from_payload(files_lane)` + a `TreeObservation` built by
//! walking the live root exactly like capture/diff observe it + a
//! `ReconcilePolicy`. The bridge rules pinned by the plan doc:
//!
//! - `entries` are STRICT `ManifestEntry::parse` over the scope-selected
//!   payload rows — NEVER derived from effects, so chmod repair never loses
//!   its full entry list;
//! - `delete_paths` are the plan's `Effect::Delete` paths (structurally
//!   disarmed under any effective scope);
//! - `protected_by_boundary`/`inert_by_boundary` are the like-named
//!   conflicts with the boundary rendered as the pinned string the executor
//!   and renderer already speak (`checkpoint-store`, `state-lane-floor`, or
//!   the protected name itself);
//! - absolute boundary inputs (`store_root_real`, `floor_paths`) stay on
//!   the caller side; the policy receives only root-relative prefixes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use checkpoint_capture::payload::root_identity;
use checkpoint_capture::walk::{lexical_resolve, Boundary as WalkBoundary, WalkEntryKind};
use checkpoint_capture::IgnoreSet;
use checkpoint_cas::BlobReader;
use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue, RecordId};

use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_history::Error as HistoryError;
use checkpoint_reconcile::manifest::{
    ObservedEntry, SpecialEntry, SpecialKind, TreeManifest, TreeObservation,
};
use checkpoint_reconcile::plan::{plan_reconcile, Boundary, Conflict, Effect};
use checkpoint_reconcile::policy::ReconcilePolicy;

use checkpoint_restore::announce::{CapturedPaths, ManifestEntry};
use checkpoint_restore::execute::{RestorePlan, RootOverrideEvidence};
use checkpoint_store::Publisher;

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Floors declared inside the restore root, resolved absolute
/// (`floorsInsideRoot`, `src/files-lane.mjs:661-667`): rows with a non-empty
/// string `path`, lexically resolved against `root`, kept only when strictly
/// INSIDE (a floor that IS the root is dropped — the JS comparison demands
/// `resolve(floor.path) !== resolve(root)`).
pub fn floors_inside_root(root: &Path, floors: &[JsonValue]) -> Vec<PathBuf> {
    let resolved_root = lexical_resolve(root);
    floors
        .iter()
        .filter_map(|floor| {
            let path = floor.as_object()?.get("path")?.as_str()?;
            if path.is_empty() {
                return None;
            }
            let resolved = lexical_resolve(Path::new(path));
            if resolved != resolved_root && resolved.starts_with(&resolved_root) {
                Some(resolved)
            } else {
                None
            }
        })
        .collect()
}

/// Does a selector name this manifest path? Port of `inSelection`
/// (`src/files-lane.mjs:1000-1007`): `""` selects the whole root; otherwise
/// the path itself or a directory prefix carrying its own separator — never
/// a substring test (`src/app` must NOT match `src/apple.txt`).
pub fn in_selection(selectors: &[String], rel_path: &str) -> bool {
    selectors.iter().any(|selector| {
        selector.is_empty() || rel_path == selector || rel_path.starts_with(&format!("{selector}/"))
    })
}

/// Case-folded "did you mean" candidates for an unmatched selector: entries
/// equal to it case-insensitively, or living directly beneath it. At most 5,
/// sorted.
pub fn near_misses(entries_paths: &[String], selector: &str) -> Vec<String> {
    // CASE-FOLD BOTH ARMS and keep MANIFEST order, first 5
    // (take-verb.mjs:328-337): the Windows answer compares lowercased
    // entry paths against the lowercased selector for equality AND the
    // dir-prefix arm alike.
    let folded = selector.to_lowercase();
    let dir_prefix = format!("{folded}/");
    entries_paths
        .iter()
        .filter(|candidate| {
            let lower = candidate.to_lowercase();
            lower == folded || lower.starts_with(&dir_prefix)
        })
        .take(5)
        .cloned()
        .collect()
}

/// Every path any checkpoint ever held in the named lane
/// (`capturedPaths`, `src/store.mjs:1262-1284`). A record without the lane
/// simply held nothing and is skipped; ANY other error means the answer is
/// incomplete, and an incomplete answer to this question is not an answer —
/// [`CapturedPaths::CannotTell`], never a confident empty set.
pub fn captured_paths(publisher: &Publisher) -> CapturedPaths {
    let paths = publisher.paths();
    let blobs = BlobReader::new(paths);
    let registry = LaneRegistryReader::engine_lanes();
    let records = RecordStoreReader::new(&paths.records_dir);
    let mut set = BTreeSet::new();

    let mut run = || -> Result<(), HistoryError> {
        for id in records.list_ids()? {
            let record_id = RecordId::new(id)?;
            let record = records.read(&record_id)?;
            match read_manifest(&blobs, &registry, &record, FILES_LANE) {
                Ok(payload) => {
                    if let Some(entries) = payload
                        .as_object()
                        .and_then(|o| o.get("entries"))
                        .and_then(JsonValue::as_array)
                    {
                        for entry in entries {
                            if let Some(path) = entry
                                .as_object()
                                .and_then(|o| o.get("path"))
                                .and_then(JsonValue::as_str)
                            {
                                set.insert(path.to_string());
                            }
                        }
                    }
                }
                Err(err) => {
                    // HANDLER: a lane genuinely absent from a record is not a
                    // failure — it held nothing. Every other error propagates
                    // to the cannot-tell handler below rather than shrinking
                    // the enumerated path set silently.
                    if err.code_string() == "lane/absent" {
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        Ok(())
    };

    match run() {
        Ok(()) => CapturedPaths::Enumerated(set),
        Err(err) => CapturedPaths::CannotTell {
            reason: history_reason(&err),
        },
    }
}

/// `${error?.code ?? "error"}: ${error?.message ?? String(error)}` — the JS
/// cannot-tell reason spelling, over the read-side error type.
fn history_reason(err: &HistoryError) -> String {
    match err {
        HistoryError::Checkpoint(e) => format!("{}: {}", e.code, e.message),
        HistoryError::Io(e) => format!("{}: {e}", checkpoint_history::os_code(e)),
    }
}

// ---------------------------------------------------------------------------
// The shared planning composition
// ---------------------------------------------------------------------------

/// A planned restore plus the context the ceremony renders beside it.
#[derive(Clone)]
pub struct PlannedRestore {
    /// The plan the Wave-2 executor consumes. `source_tip` is left `None` —
    /// the caller fills it via `rescue::witness_source`.
    pub plan: RestorePlan,
    /// Scoped strays kept in place, BY NAME (`LeftAlone` conflicts).
    pub left_alone: Vec<String>,
    /// The lexically-resolved root the observation was made against.
    pub target_root: PathBuf,
    /// The files payload's own captured root id, echoed when present.
    pub files_root_id: Option<String>,
}

impl std::fmt::Debug for PlannedRestore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlannedRestore")
            .field("left_alone", &self.left_alone)
            .field("target_root", &self.target_root)
            .field("files_root_id", &self.files_root_id)
            .field("delete_paths", &self.plan.delete_paths.len())
            .field("entries", &self.plan.entries.len())
            .finish_non_exhaustive()
    }
}

/// Build a [`RestorePlan`] for the files payload onto the live tree at
/// `target_root`, through the shared reconciliation planner.
///
/// - `floor_paths`: state-lane floors, ABSOLUTE, read by the CALLER from the
///   state lane (load/take read that lane themselves);
/// - `store_root_real`: the real-resolved store root when the store lives
///   inside the planned tree, else `None`;
/// - `scope`: caller-supplied selectors (takes precedence over the payload's
///   captured scope), validated by the planner;
/// - `accept_different_root`: consents to a root-identity mismatch once.
///
/// Observation failures refuse typed `verbs/observe-failed` naming the
/// path; a malformed entry refuses the strict parser's own
/// `restore/manifest-entry-invalid`; an override emitted with an unobserved
/// side refuses `verbs/bad-root-override`.
#[allow(clippy::too_many_arguments)]
#[allow(unused_variables)] // composition door: witness/rescue work beside this plan
pub fn build_restore_plan(
    publisher: &Publisher,
    files_payload: &JsonValue,
    target_root: &Path,
    authority: &checkpoint_restore::LiveTreeAuthority,
    store_root_real: Option<&Path>,
    floor_paths: Vec<PathBuf>,
    scope: Option<Vec<String>>,
    accept_different_root: bool,
) -> Result<PlannedRestore, CheckpointError> {
    // AUTHORITY-BOUND PLANNING (Wave-3 review P1): the caller acquires its
    // LiveTreeAuthority FIRST and hands the owned handle here — the plan
    // is derived from the SAME witnessed directory execution will own.
    // The publisher pins WHICH store the payload came from.
    // The checkpoint side: decoded, C5-validated, scope-checked upstream.
    let manifest = TreeManifest::from_payload(files_payload)?;

    // The dest side: the live tree observed EXACTLY like diff/tree.rs
    // observes it — boundaries before anything, empty ignore set (the
    // planner classifies strays against the ignore patterns CAPTURED WITH
    // THE MANIFEST), streaming hashes under the capture ceiling.
    let target_path = lexical_resolve(target_root);
    let observation = observe_tree_through(authority, &target_path, store_root_real, &floor_paths)?;

    // Absolute boundary inputs become ROOT-RELATIVE prefixes; the plan
    // itself never names an absolute path (Gate-1 pin).
    let policy = ReconcilePolicy {
        scope,
        accept_different_root,
        expect_root_id: None,
        root_override_captured_for: None,
        store_prefix: relative_prefix(&target_path, store_root_real),
        floor_prefixes: relative_prefixes(&target_path, &floor_paths),
        ..ReconcilePolicy::default()
    };
    let rp = plan_reconcile(&manifest, &observation, &policy)?;

    // EFFECTIVE SELECTION (files-lane.mjs:707): caller scope first, then the
    // scope captured with the manifest — recomputed the same way
    // plan_reconcile does.
    let effective_scope: Option<Vec<String>> = policy
        .scope
        .clone()
        .or_else(|| manifest.scope().map(<[String]>::to_vec));

    // ENTRIES LAW: strict parse of every row of the EFFECTIVE selection of
    // the raw payload — never derived from effects, so chmod repair keeps
    // its full entry list even where bytes matched and no effect row exists.
    let raw_entries = files_payload
        .as_object()
        .and_then(|o| o.get("entries"))
        .and_then(JsonValue::as_array)
        .ok_or_else(|| {
            error::refusal(
                "restore/manifest-entry-invalid",
                "files payload carries no entries list",
                JsonObject::new(),
            )
        })?;
    let mut entries = Vec::with_capacity(raw_entries.len());
    for row in raw_entries {
        let selected = match &effective_scope {
            Some(selectors) => row
                .as_object()
                .and_then(|o| o.get("path"))
                .and_then(JsonValue::as_str)
                .is_some_and(|path| in_selection(selectors, path)),
            None => true,
        };
        if selected {
            entries.push(ManifestEntry::parse(row)?);
        }
    }

    // delete_paths := Effect::Delete paths. Under ANY effective scope the
    // delete branch is unreachable by construction (the take test proves
    // it); this projection adds no opinion of its own.
    let delete_paths: Vec<String> = rp
        .effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Delete { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();

    // Boundary facts, rendered as the strings the executor and the
    // announcement renderer already speak (checkpoint-restore::resolve).
    let protected_by_boundary: Vec<(String, String)> = rp
        .conflicts
        .iter()
        .filter_map(|conflict| match conflict {
            Conflict::ProtectedByBoundary { path, boundary } => {
                Some((path.clone(), boundary_string(boundary)))
            }
            _ => None,
        })
        .collect();
    let inert_by_boundary: Vec<(String, String)> = rp
        .conflicts
        .iter()
        .filter_map(|conflict| match conflict {
            Conflict::InertByBoundary { path, boundary } => {
                Some((path.clone(), boundary_string(boundary)))
            }
            _ => None,
        })
        .collect();

    // Scoped strays kept in place, carried beside the plan BY NAME.
    let mut left_alone: Vec<String> = rp
        .conflicts
        .iter()
        .filter_map(|conflict| match conflict {
            Conflict::LeftAlone { path } => Some(path.clone()),
            _ => None,
        })
        .collect();
    left_alone.sort();

    // The different-root fact, TYPED: an override with an unobserved side
    // cannot be bound into consent evidence — refuse instead of guessing.
    let root_override = match &rp.root_override {
        None => None,
        Some(override_) => match (
            &override_.expected_root_id,
            &override_.actual_root_id,
        ) {
            (Some(expected), Some(actual)) => Some(RootOverrideEvidence {
                expected_root_id: expected.clone(),
                actual_root_id: actual.clone(),
            }),
            _ => {
                return Err(error::refusal(
                    "verbs/bad-root-override",
                    "the planner accepted a different root but could not witness both identities; refusing to build an unwitnessable plan",
                    JsonObject::from([
                        (
                            "expected_root_id",
                            nullable_str(override_.expected_root_id.as_deref()),
                        ),
                        (
                            "actual_root_id",
                            nullable_str(override_.actual_root_id.as_deref()),
                        ),
                    ]),
                ))
            }
        },
    };

    let files_root_id = files_payload
        .as_object()
        .and_then(|o| o.get("root_id"))
        .and_then(JsonValue::as_str)
        .map(str::to_string);

    Ok(PlannedRestore {
        plan: RestorePlan {
            // Caller fills via rescue::witness_source / take ref resolution.
            source_tip: None,
            delete_paths,
            entries,
            store_root_real: store_root_real.map(Path::to_path_buf),
            floor_paths,
            protected_by_boundary,
            inert_by_boundary,
            root_override,
        },
        left_alone,
        target_root: target_path,
        files_root_id,
    })
}

/// Observe the live tree through rooted authority, mirroring diff/tree.rs
/// `observe_tree`: links recorded AS LINKS and never followed, files
/// stream-hashed under the role budget with unreadable content named (never
/// treated as unchanged), specials named separately. Any observation failure
/// refuses typed `verbs/observe-failed` naming the path.
/// Observe through a handle the CALLER already owns — never open the root
/// by name again (a name can be swapped between open and walk; a witnessed
/// handle cannot).
fn observe_tree_through(
    authority: &checkpoint_restore::LiveTreeAuthority,
    target_path: &Path,
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
) -> Result<TreeObservation, CheckpointError> {
    let walk = || -> Result<TreeObservation, CheckpointError> {
        // An empty ignore set is a real absence: the walk must SEE ignored
        // paths so the planner can classify them against the patterns
        // captured with the manifest. The walk and every hash go THROUGH
        // the owned authority's read-only doors — the root is never
        // re-opened by name.
        let ignore = IgnoreSet::none();
        let mut boundary = WalkBoundary::new(target_path).with_floor_paths(floor_paths.to_vec());
        if let Some(store) = store_root_real {
            boundary = boundary.with_store_root(store);
        }
        let walked = authority.walk_observed(&boundary, &ignore)?;

        let mut dest = TreeObservation {
            root_id: Some(root_identity(target_path)),
            entries: Vec::with_capacity(walked.entries.len()),
            specials: Vec::with_capacity(walked.skipped.len()),
        };
        for entry in walked.entries {
            match entry.kind {
                WalkEntryKind::Link { target } => dest.entries.push(ObservedEntry::Link {
                    path: entry.path,
                    target,
                }),
                WalkEntryKind::File { size, mode } => {
                    // Stream-hash under the capture ceiling; bytes discarded.
                    let hash = match authority.hash_file_observed(&entry.path) {
                        // Existed at listing time, gone by read time: NOT
                        // PROVEN — the planner fails closed to "write it".
                        Ok(Some(hex)) => ContentHash::new(hex).ok(),
                        Ok(None) => None,
                        Err(_) => None,
                    };
                    dest.entries.push(ObservedEntry::File {
                        path: entry.path,
                        size,
                        hash,
                        mode,
                    });
                }
            }
        }
        for skipped in walked.skipped {
            dest.specials.push(SpecialEntry {
                path: skipped.path,
                kind: special_kind(&skipped.kind),
            });
        }
        Ok(dest)
    };

    walk().map_err(|err| {
        error::refusal(
            "verbs/observe-failed",
            format!(
                "could not observe the live tree at {} ({}: {})",
                target_path.display(),
                err.code,
                err.message
            ),
            JsonObject::from([("path", JsonValue::from(target_path.display().to_string()))]),
        )
    })
}

fn special_kind(kind: &str) -> SpecialKind {
    match kind {
        "fifo" => SpecialKind::Fifo,
        "socket" => SpecialKind::Socket,
        "block-device" => SpecialKind::BlockDevice,
        "character-device" => SpecialKind::CharacterDevice,
        _ => SpecialKind::Unknown,
    }
}

/// The pinned boundary spellings the executor and announcement renderer
/// already speak (`checkpoint-restore::resolve::boundary_for`):
/// `checkpoint-store`, `state-lane-floor`, or the protected name itself.
fn boundary_string(boundary: &Boundary) -> String {
    match boundary {
        Boundary::ProtectedName(name) => name.clone(),
        Boundary::CheckpointStore => "checkpoint-store".to_string(),
        Boundary::StateFloor => "state-lane-floor".to_string(),
    }
}

/// Root-relative POSIX prefix of `candidate` inside `root`, lexically;
/// `None` when it lives outside the planned tree. `Some("")` means the
/// candidate IS the root (everything beneath protected — the policy's own
/// reading). Mirrors diff/tree.rs.
fn relative_prefix(root: &Path, candidate: Option<&Path>) -> Option<String> {
    let candidate = candidate?;
    let root = lexical_resolve(root);
    let candidate = lexical_resolve(candidate);
    let rel = candidate.strip_prefix(&root).ok()?;
    Some(
        rel.components()
            .map(|component| component.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn relative_prefixes(root: &Path, candidates: &[PathBuf]) -> Vec<String> {
    candidates
        .iter()
        .filter_map(|candidate| relative_prefix(root, Some(candidate)))
        .collect()
}

fn nullable_str(value: Option<&str>) -> JsonValue {
    match value {
        Some(v) => JsonValue::Str(v.to_string()),
        None => JsonValue::Null,
    }
}

#[cfg(test)]
fn test_authority(root: &Path) -> checkpoint_restore::LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    checkpoint_restore::LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_capture::payload::CaptureRequest;
    use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};
    use std::sync::atomic::{AtomicU64, Ordering};

    // ---------------------------------------------------------------------
    // Disposable fixtures (mirrors crates/checkpoint-diff tests/tree_form.rs)
    // ---------------------------------------------------------------------

    fn unique_temp(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-verbs-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            TempDir {
                path: unique_temp(label),
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn clock() -> String {
        "2026-04-05T06:07:08.000Z".to_string()
    }

    /// A disposable store + one saved snapshot of a seeded project root.
    struct Fixture {
        project: TempDir,
        store: TempDir,
        record_id: String,
    }

    fn fixture(label: &str, seed: impl FnOnce(&Path)) -> Fixture {
        let project = TempDir::new(&format!("{label}-proj"));
        seed(&project.path);
        let store = TempDir::new(&format!("{label}-store"));
        checkpoint_store::init_store(&store.path, "verbs-project", "verbs-root", || {
            1_767_225_600_000
        })
        .unwrap();
        let publisher = Publisher::open(&store.path).unwrap();
        let mut journey = SaveJourney {
            publisher: &publisher,
            project_id: "verbs-project",
            root_id: "verbs-root",
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            now: &clock,
            files: Some(FilesJourneySpec {
                root_path: project.path.clone(),
                request: CaptureRequest {
                    store_root: Some(store.path.clone()),
                    ..Default::default()
                },
            }),
            env: None,
            state: None,
            parent: None,
        };
        let receipt = save_journey(&mut journey).unwrap();
        // save_journey moves no head (Gate-3 scope); the record id IS the ref.
        let record_id = receipt.save.record.id().as_str().to_string();
        Fixture {
            project,
            store,
            record_id,
        }
    }

    fn seed_small(base: &Path) {
        std::fs::write(base.join("a.txt"), b"alpha\n").unwrap();
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/b.txt"), b"beta\n").unwrap();
    }

    /// The saved files-lane payload, read back through the store's own
    /// read model.
    fn files_payload(fixture: &Fixture) -> JsonValue {
        let reader = checkpoint_history::store::StoreReader::new(&fixture.store.path);
        let from = reader.resolve(Some(&fixture.record_id)).unwrap();
        let record_id = RecordId::new(from.id).unwrap();
        let record = reader.records.read(&record_id).unwrap();
        read_manifest(&reader.blobs, &reader.registry, &record, FILES_LANE).unwrap()
    }

    fn publisher_of(fixture: &Fixture) -> Publisher {
        Publisher::open(&fixture.store.path).unwrap()
    }

    // ---------------------------------------------------------------------
    // floors_inside_root
    // ---------------------------------------------------------------------

    #[test]
    fn floors_inside_root_keeps_inside_drops_equal_and_outside() {
        let root = unique_temp("floor-root");
        let inside = root.join("state/floor.json");
        let outside = unique_temp("floor-outside").join("f.json");

        let mk = |p: &str| {
            JsonValue::Object(JsonObject::from([("path", JsonValue::from(p.to_string()))]))
        };
        let floors = vec![
            mk(&inside.display().to_string()),
            mk(&root.display().to_string()), // IS the root → excluded
            mk(&outside.display().to_string()),
            mk(""),          // non-empty string law
            JsonValue::Null, // no object → skipped
            mk(&root.join("./x/../rel-floor").display().to_string()),
        ];
        let got = floors_inside_root(&root, &floors);
        assert_eq!(got.len(), 2);
        assert!(got.contains(&inside));
        assert!(got.contains(&root.join("rel-floor")));
        assert!(!got.contains(&root));
    }

    // ---------------------------------------------------------------------
    // in_selection
    // ---------------------------------------------------------------------

    #[test]
    fn selection_is_exact_or_dir_prefix_never_substring() {
        let selectors = vec!["src/app".to_string()];
        assert!(in_selection(&selectors, "src/app"));
        assert!(in_selection(&selectors, "src/app/main.rs"));
        // NO SUBSTRING-SIBLING law: src/app does not reach src/apple.txt.
        assert!(!in_selection(&selectors, "src/apple.txt"));
        assert!(!in_selection(&selectors, "src"));
        // "" selects the whole root.
        assert!(in_selection(&[String::new()], "anything/at/all"));
    }

    #[test]
    fn near_misses_fold_case_cap_at_five() {
        let paths: Vec<String> = ["Sub/b.txt", "SUB/c.txt", "sub/deep/d.txt", "other.txt"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // Case-folded equality hits.
        assert_eq!(
            near_misses(&paths, "sub/b.TXT"),
            vec!["Sub/b.txt".to_string()]
        );
        // Direct children of the selector count too (case-sensitive prefix).
        let children = near_misses(&paths, "sub");
        assert!(children.contains(&"sub/deep/d.txt".to_string()));
        assert!(!children.contains(&"other.txt".to_string()));
        // Max 5.
        let many: Vec<String> = (0..8).map(|i| format!("sub/f{i}.txt")).collect();
        assert_eq!(near_misses(&many, "sub").len(), 5);
    }

    // ---------------------------------------------------------------------
    // captured_paths over a real disposable publisher
    // ---------------------------------------------------------------------

    #[test]
    fn captured_paths_enumerates_a_saved_snapshot_and_empty_store() {
        // An EMPTY store is a real enumerated-empty, not cannot-tell.
        let empty = TempDir::new("captured-empty");
        checkpoint_store::init_store(&empty.path, "p", "r", || 0).unwrap();
        let publisher = Publisher::open(&empty.path).unwrap();
        match captured_paths(&publisher) {
            CapturedPaths::Enumerated(set) => assert!(set.is_empty()),
            CapturedPaths::CannotTell { reason } => {
                panic!("an empty store enumerates fine, got: {reason}")
            }
        }

        let fx = fixture("captured", seed_small);
        let publisher = publisher_of(&fx);
        match captured_paths(&publisher) {
            CapturedPaths::Enumerated(set) => {
                assert!(set.contains("a.txt"), "{set:?}");
                assert!(set.contains("sub/b.txt"), "{set:?}");
            }
            CapturedPaths::CannotTell { reason } => {
                panic!("a healthy store enumerates, got: {reason}")
            }
        }
    }

    // ---------------------------------------------------------------------
    // build_restore_plan
    // ---------------------------------------------------------------------

    #[test]
    fn build_restore_plan_plans_the_whole_payload_onto_the_same_tree() {
        let fx = fixture("plan-happy", seed_small);
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);

        let authority = test_authority(&fx.project.path);
        let planned = build_restore_plan(
            &publisher,
            &payload,
            &fx.project.path,
            &authority,
            None,
            Vec::new(),
            None,
            false,
        )
        .unwrap();

        // Every seeded row parsed strictly — including files whose bytes
        // already match (no effect row exists for them; the entry list MUST
        // still be complete so chmod repair survives).
        let mut names: Vec<&str> = planned.plan.entries.iter().map(|e| e.path()).collect();
        names.sort();
        assert_eq!(names, vec!["a.txt", "sub/b.txt"]);
        // Nothing changed since capture: nothing deleted, nothing left alone.
        assert!(planned.plan.delete_paths.is_empty());
        assert!(planned.left_alone.is_empty());
        assert!(planned.plan.root_override.is_none());
        // The payload's root identity echoes back.
        assert_eq!(
            planned.files_root_id.as_deref(),
            payload
                .as_object()
                .unwrap()
                .get("root_id")
                .and_then(JsonValue::as_str)
        );
        // source_tip stays caller-owned.
        assert!(planned.plan.source_tip.is_none());
    }

    #[test]
    fn build_restore_plan_scopes_entries_and_disarms_deletes() {
        let fx = fixture("plan-scoped", seed_small);
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);

        // Strays inside the selection would be deleted by a whole-root
        // plan but are merely KEPT and NAMED here; strays OUTSIDE the
        // selection are not named at all (files-lane.mjs:862-870).
        std::fs::write(fx.project.path.join("sub/stray.txt"), b"stray\n").unwrap();
        std::fs::write(fx.project.path.join("unselected.txt"), b"x\n").unwrap();

        let authority = test_authority(&fx.project.path);
        let planned = build_restore_plan(
            &publisher,
            &payload,
            &fx.project.path,
            &authority,
            None,
            Vec::new(),
            Some(vec!["sub".to_string()]),
            false,
        )
        .unwrap();

        let names: Vec<&str> = planned.plan.entries.iter().map(|e| e.path()).collect();
        assert_eq!(names, vec!["sub/b.txt"]);
        // Deletes disarmed under any effective scope; in-selection strays
        // NAMED, out-of-selection ones silent.
        assert!(planned.plan.delete_paths.is_empty());
        assert_eq!(planned.left_alone, vec!["sub/stray.txt".to_string()]);
    }

    #[test]
    fn build_restore_plan_refuses_a_different_root_without_consent() {
        let fx = fixture("plan-root", seed_small);
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);

        // An unrelated fresh directory has a different root identity.
        let elsewhere = TempDir::new("plan-root-other");
        let authority = test_authority(&elsewhere.path);
        let err = build_restore_plan(
            &publisher,
            &payload,
            &elsewhere.path,
            &authority,
            None,
            Vec::new(),
            None,
            false,
        );
        assert!(err.is_err());
        assert_eq!(
            err.err().map(|e| e.code).unwrap_or_default(),
            "files/root-mismatch"
        );
    }
}
