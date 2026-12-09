//! checkpoint-reconcile — one pure tree reconciliation planner shared by
//! diff, take, restore, prove, and future merge planning, plus the
//! scratch-only materializer that executes a plan under
//! `ScratchMaterializeAuthority`.
//!
//! No live-tree authority is exposed by the planner or the scratch
//! materializer.
//!
//! # Design
//!
//! - [`plan::plan_reconcile`] is the DECISION LOGIC of "what would change if
//!   this manifest were restored onto this tree" — the one planner
//!   `restore-files`, `load`, `take`, `diff` (tree form) and `prove` all
//!   share. The planner is PURE — the tree walk and hashing move to the
//!   caller, which hands the
//!   observations in as data ([`manifest::TreeObservation`]). The rules are
//!   in `DESIGN-NOTES.md`.
//! - [`materialize::scratch_materialize`] is the scratch-only half of the
//!   shared materializer. It executes through `checkpoint-fs` `RootedDir`
//!   durable writes only, re-hashes every blob against the plan's
//!   expectation before a byte lands, and returns per-entry outcome
//!   RECORDS — data the integrity crate maps onto prove's
//!   `matched | wrong-bytes | missing | cannot-tell` vocabulary. This
//!   crate never invents verdicts, never deletes, never follows a
//!   symlink, and never touches a live tree.
//!
//! # What is deliberately NOT here
//!
//! - No deletion of anything, anywhere. The plan can DESCRIBE a delete
//!   (restore semantics needs the plan to say it); the scratch
//!   materializer has no delete primitive and refuses a plan whose delete
//!   effect has a present target.
//! - Symlink creation and chmod DO execute in the scratch (through
//!   `checkpoint-fs` `create_symlink`/`chmod`),
//!   reported as [`materialize::EntryOutcome::Linked`] /
//!   `Chmodded` / `ChmodSkipped`: prove must rehearse the same effects real
//!   FILES recovery performs.
//! - Ignore-file PARSING stays capture-side; rescue CAPTURE's store-backed
//!   impl (`StoreRescue`) lives in checkpoint-verbs so this crate stays
//!   below the {store,integrity} knot.
#![forbid(unsafe_code)]

pub mod announce;
mod apfs;
pub mod consequence_json;
pub mod describe;
pub mod engine;
pub mod execute;
pub mod fresh;
mod glob;
pub mod manifest;
pub mod materialize;
#[cfg(test)]
mod moved_restore_tests;
pub mod plan;
pub mod policy;
pub mod rescued;
pub mod resolve;
pub mod restore_command;
mod restore_names;
mod text;
pub mod write;

pub use crate::engine::{BlobSource, MODE_OBSERVABLE};
use crate::engine::{CoreOptions, EngineFailure, EngineOutcome, MaterializeEffect};
use checkpoint_format::CheckpointError;
use checkpoint_fs::PlatformRootedDir;
use std::path::{Component, Path, PathBuf};

pub use announce::{
    assess_delete_set, render_announcement, Announcement, CapturedPaths, DeleteThresholds,
    DEFAULT_DELETE_THRESHOLDS,
};
pub use checkpoint_fs::SymlinkOutcome;
pub use consequence_json::{announcement_json, assessment_json, frozen_announcement_json};
pub use describe::{
    describe_delete_set, describe_write_set, inspect_intent, inspect_intent_at,
    inspect_intent_in_store, interrupted_restore_advice, record_intent, record_intent_at,
    release_record_by_hand, unreadable_intent_advice, AnnouncedTotals, BlockedAdvice, Lineage,
    RescueNote, RestoreInspection, RestoreIntent, RestorePhase, RestoreTarget, VERB_LOAD,
    VERB_RESTORE_FILES, VERB_TAKE,
};
#[doc(hidden)]
/// Mechanical same-symbol evidence for the shared-core proofs.
pub use engine::{default_write_threads, engine_effect_applications, parallel_map};
pub use execute::{
    confirm_plan, execute_restore, execute_restore_with, ConsentToken, ExecuteArgs, ExecuteOutcome,
    RestoreContext, RestorePlan, RootOverrideEvidence,
};
pub use fresh::{
    fresh_plan, materialize_new_tree, stage_new_tree, write_fresh_tree, write_fresh_tree_stat,
    Durability, FreshOptions, FreshReport, Rehashing, StagedTree, VerifiedBlobs, WrittenStats,
    DEFAULT_BYTES_IN_FLIGHT, STAGING_PREFIX as FRESH_STAGING_PREFIX,
};
pub use manifest::{
    ManifestEntry, ObservedEntry, SpecialEntry, SpecialKind, TreeManifest, TreeObservation,
    MODE_MASK,
};
pub use materialize::{
    scratch_materialize, scratch_materialize_parallel, scratch_materialize_with_options,
    EntryOutcome, MaterializeOptions, MaterializeReport, ScratchMaterializeAuthority,
};
pub use plan::{
    candidate_collision_parents, plan_reconcile, Boundary, Conflict, DestinationMatcher, Effect,
    ObservedKind, PlanSummary, ReconcilePlan, RootOverride,
};
pub use policy::{boundary_differs_by_case, ReconcilePolicy};
pub use rescued::{RescueDigests, RescuedEntry};

// THE RESCUE SINK CONTRACT (no store dependency): destructive execution is
// generic over WHO captures the pre-restore tree. The store-backed impl
// (`StoreRescue`) lives in checkpoint-verbs because it needs checkpoint-store,
// which this crate must sit below (structural wall).
/// A rescue reference: what execute hands back as the recoverable identity.
#[derive(Debug, Clone)]
pub struct RescueRef {
    pub ref_: String,
    pub head: Option<String>,
    /// The full id of the rescue checkpoint, when the sink knows it. `--abort`
    /// goes back to exactly this record, never to whatever a name resolves to
    /// later; `None` only for a sink that cannot say (and for nothing-to-rescue).
    pub id: Option<String>,
    /// What the rescue holds, path by path, with the digests it read. The
    /// executor refuses to delete or replace a file whose bytes are not the
    /// ones recorded here (docs/HAZARDS.md S2-1), so a sink that cannot say
    /// (`None`) cannot stand behind a restore that changes anything: the run
    /// stops, before it records an intent, with `restore/rescue-unverifiable`.
    pub digests: Option<RescueDigests>,
}

/// Maximum JSON value widths for a rescue identity, including quotes or
/// `null`. The default covers store rescue identities: a validated ASCII
/// head of at most 128 bytes, with a serial of at most 64 hex digits in the
/// `head@serial` reference and a 64-digit record ID.
#[derive(Debug, Clone, Copy)]
pub struct RescueIdentityBudget {
    pub reference: usize,
    pub head: usize,
    pub id: usize,
}

impl Default for RescueIdentityBudget {
    fn default() -> Self {
        Self {
            reference: 128 + 1 + 64 + 2,
            head: 128 + 2,
            id: 64 + 2,
        }
    }
}

/// THE RESCUE RULE, as a type: there is deliberately no flag to skip it.
///
/// A sink may answer [`NOTHING_TO_RESCUE`] and only that way skip: when the
/// capture it just took holds nothing and skipped nothing, there is nothing
/// in the directory for the restore to lose, and a head holding nothing
/// protects nobody.
pub trait RescueSink {
    fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError>;

    /// A read-only upper bound for identities this sink can return. The
    /// executor reserves that space in every intent phase before allowing
    /// capture to publish anything. Sinks with a different identity format
    /// declare its encoded bounds here.
    fn intent_identity_budget(&self) -> RescueIdentityBudget {
        RescueIdentityBudget::default()
    }

    /// Capture with the listed paths a restore will need to find in the
    /// rescue. Sinks that capture the whole tree can use the default.
    fn capture_with_required_paths(
        &self,
        root: &Path,
        _required: &[&str],
    ) -> Result<RescueRef, CheckpointError> {
        self.capture(root)
    }

    /// Capture through the directory authority that planned the restore.
    fn capture_from_authority(
        &self,
        authority: &LiveTreeAuthority,
        required: &[&str],
    ) -> Result<RescueRef, CheckpointError> {
        self.capture_with_required_paths(authority.root_real(), required)
    }
}

/// The reference a [`RescueSink`] returns when the directory held nothing.
/// It is not a checkpoint; [`rescue_ref_or_none`] turns it into `None`.
pub const NOTHING_TO_RESCUE: &str = "nothing-to-rescue";

/// Does this capture prove the directory holds nothing a restore could lose?
/// It must have no entry AND no skipped one: an unreadable file, a mount
/// point or a special file is something the walk could not claim, and a
/// directory with one of those is not known to be empty. A payload of an
/// unexpected shape proves nothing.
pub fn capture_holds_nothing(outcome: &checkpoint_capture::CaptureOutcome) -> bool {
    outcome.notices.is_empty()
        && outcome
            .payload
            .as_object()
            .and_then(|payload| payload.get("entries"))
            .and_then(checkpoint_format::JsonValue::as_array)
            .is_some_and(|entries| entries.is_empty())
}

/// `Some(ref)` for a rescue that exists, `None` for none or the
/// [`NOTHING_TO_RESCUE`] answer.
pub fn rescue_ref_or_none(rescue_ref: Option<String>) -> Option<String> {
    rescue_ref.filter(|r| r != NOTHING_TO_RESCUE)
}

/// The sentence a restore-like verb prints about its rescue: where the old
/// tree went (`what` is `pre-load`, `pre-take` or `pre-restore`; `tail` says
/// before what), or that nothing the restore would replace was present.
pub fn rescue_sentence(what: &str, rescue_ref: Option<&str>, tail: &str) -> String {
    match rescue_ref {
        Some(rescue_ref) => format!("rescued the {what} tree as checkpoint {rescue_ref} {tail}"),
        None => "nothing the restore would replace was present, so there was nothing to rescue"
            .to_string(),
    }
}

/// The write-authority token for live-tree mutation.
/// STRUCTURAL WALL: this type lives in the SAME crate
/// as the constructive effect engine AND the complete destructive facade.
/// Its public surface grants OBSERVATION ONLY (`walk_observed`,
/// `hash_file_observed`); every mutator and the engine door are
/// `pub(crate)` here, unreachable from any other crate — Rust has no friend
/// crates, so the wall is ownership, not naming. The ONLY public live
/// mutation operation anywhere in the workspace is [`execute_restore`], the
/// complete safe transaction: consent receipt bound to the measured
/// consequence, mandatory rescue capture before the first unlink, durable
/// intent at every phase boundary, per-effect plan verification, typed
/// refusals end to end (compile-fail proof:
/// `tests/seal_boundary_compile_fail.rs`).
pub struct LiveTreeAuthority {
    root_real: PathBuf,
    /// The OWNED witnessed handle. Every mutator runs through THIS.
    rooted: PlatformRootedDir,
    /// The root's name rules, asked once of the held handle (W24).
    names: checkpoint_fs::NameSemantics,
    /// Whether subdirectories on this root's filesystem can carry independent
    /// per-directory case-folding flags (`FS_CASEFOLD_FL` on ext4/f2fs/tmpfs/bcachefs).
    per_dir_casefold: bool,
    apfs_names: Option<checkpoint_fs::apfs::ApfsNamePolicy>,
    native_apfs: bool,
    #[cfg(target_os = "macos")]
    filesystem_type: std::io::Result<String>,
    /// Per-directory semantics probes cached on demand (W24).
    dir_probes:
        std::sync::Mutex<std::collections::HashMap<String, checkpoint_fs::DirSemanticsProbe>>,
    /// Test-only directory semantics overrides preserved across `clear_dir_probes`.
    #[cfg(any(test, feature = "test-seams"))]
    dir_probe_overrides:
        std::sync::Mutex<std::collections::HashMap<String, checkpoint_fs::DirSemanticsProbe>>,
}

impl LiveTreeAuthority {
    /// Mint the token FROM an already-witnessed rooted handle. The claimed
    /// path must canonicalize to a directory whose witnessed identity
    /// matches the handle's own. Unix (macOS/darwin enters this same leg):
    /// device+inode. Windows: volume serial + file index through the win32
    /// backend witness. Remaining targets fail closed.
    pub fn from_rooted(
        mut rooted: PlatformRootedDir,
        claimed_root: &Path,
    ) -> std::io::Result<Self> {
        // A live tree is somebody's directory: nothing this authority does
        // (unlink, write, replace, chmod) may follow a path into a mount that
        // appeared after the plan was made.
        rooted.refuse_mount_crossing();
        let identity = rooted.identity();
        let root_real = std::fs::canonicalize(claimed_root)?;
        #[cfg_attr(not(unix), allow(unused_variables))] // windows re-witnesses via backend
        let meta = std::fs::metadata(&root_real)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.dev() != identity.device || meta.ino() != identity.inode {
                return Err(std::io::Error::other(
                    "live-tree authority: claimed root does not match the rooted handle's witnessed identity",
                ));
            }
        }
        #[cfg(windows)]
        {
            use checkpoint_fs::backend::DirHandle as _;
            let claimed = checkpoint_fs::backend::windows_impl::WinDir::open_root(&root_real)?;
            let claimed_identity = claimed.identity()?;
            if claimed_identity.device != identity.device
                || claimed_identity.inode != identity.inode
            {
                return Err(std::io::Error::other(
                    "live-tree authority: claimed root does not match the rooted handle's witnessed identity",
                ));
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            // FAIL CLOSED on remaining targets: no witnessed comparison, no
            // token. Nothing anywhere mints authority without proof.
            let _ = (meta, identity);
            return Err(std::io::Error::other(
                "live-tree authority: root identity verification is unimplemented on this platform; refusing to mint (fail closed)",
            ));
        }
        #[cfg(target_os = "macos")]
        let filesystem_type = rooted.filesystem_type();
        #[cfg(target_os = "macos")]
        let apfs_probe = rooted.apfs_name_policy();
        let names = rooted
            .name_semantics()
            .or(checkpoint_fs::NameSemantics::PLATFORM);
        let per_dir_casefold = rooted.supports_per_dir_casefold();
        let authority = LiveTreeAuthority {
            root_real,
            rooted,
            names,
            per_dir_casefold,
            apfs_names: None,
            native_apfs: false,
            #[cfg(target_os = "macos")]
            filesystem_type,
            dir_probes: std::sync::Mutex::new(std::collections::HashMap::new()),
            #[cfg(any(test, feature = "test-seams"))]
            dir_probe_overrides: std::sync::Mutex::new(std::collections::HashMap::new()),
        };
        #[cfg(target_os = "macos")]
        let authority = authority.with_macos_apfs_probe(apfs_probe);
        Ok(authority)
    }

    #[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
    fn with_macos_apfs_probe(mut self, probe: Option<checkpoint_fs::apfs::ApfsNamePolicy>) -> Self {
        self.apfs_names = Some(probe.unwrap_or(checkpoint_fs::apfs::ApfsNamePolicy::CONSERVATIVE));
        self.native_apfs = probe.is_some();
        self
    }

    /// Refuse a macOS destination unless its held root is on APFS, where the
    /// restore's exclusive renames and directory durability are supported.
    #[cfg(target_os = "macos")]
    pub fn require_apfs_restore_destination(&self) -> Result<(), CheckpointError> {
        use checkpoint_format::{error::refusal, JsonObject, JsonValue};

        // Decided by the held root's filesystem type, not by whether the
        // APFS name policy is in force: tests run the fallback name policy on
        // an APFS volume, and the refusal is about the volume's rename and
        // durability support.
        if matches!(self.filesystem_type.as_deref(), Ok("apfs")) {
            return Ok(());
        }
        let (description, filesystem) = match &self.filesystem_type {
            Ok(name) if !name.is_empty() => (
                format!("the destination filesystem is {name:?}"),
                JsonValue::from(name.as_str()),
            ),
            Ok(_) => (
                "the destination filesystem type is unknown".into(),
                JsonValue::Null,
            ),
            Err(error) => (
                format!("the destination filesystem type could not be determined ({error})"),
                JsonValue::Null,
            ),
        };
        Err(refusal(
            "restore/unsupported-filesystem",
            format!("macOS restores require an APFS destination, but {description}. Nothing was changed."),
            JsonObject::from([("filesystem", filesystem)]),
        ))
    }

    /// Re-witness the root binding before each destructive phase.
    pub fn revalidate_binding(&self) -> Result<(), CheckpointError> {
        self.rooted.revalidate_binding()
    }

    /// Verify that another spelling of the root opens this held directory.
    pub fn assert_root_path(&self, path: &Path) -> Result<(), CheckpointError> {
        self.rooted.assert_path_binding(path)
    }

    /// The witnessed identity as a stable string for intent records.
    pub fn identity_summary(&self) -> String {
        let id = self.rooted.identity();
        format!("{}:{}", id.device, id.inode)
    }

    /// How the destination filesystem compares and accepts names at its
    /// root: the platform's, plus whatever the filesystem holding the root
    /// says (a FAT, exFAT, SMB or NTFS mount, an unrecognised filesystem, a
    /// casefold or case-probed root on Linux; W24), asked once when this
    /// authority was minted. Every policy the verbs plan with and every
    /// boundary the executor checks start from this answer.
    pub fn name_semantics(&self) -> checkpoint_fs::NameSemantics {
        self.names
    }

    /// The macOS restore comparison. It uses the held APFS volume's case
    /// rule and folds conservatively if the probe cannot establish it.
    pub fn apfs_names(&self) -> Option<checkpoint_fs::apfs::ApfsNamePolicy> {
        self.apfs_names
    }

    pub(crate) fn folds_restore_boundaries(&self) -> bool {
        !self.native_apfs && self.names.folds_boundaries()
    }

    /// The held destination's comparison for restore boundaries on macOS.
    pub fn apfs_boundary_names(&self) -> Option<checkpoint_fs::apfs::ApfsBoundaryPolicy> {
        self.apfs_names
            .map(|names| checkpoint_fs::apfs::ApfsBoundaryPolicy {
                names,
                fold_destination: self.folds_restore_boundaries(),
            })
    }

    /// Whether subdirectories on this root's filesystem carry independent
    /// per-directory case-folding flags (`FS_CASEFOLD_FL` on Linux ext4, f2fs,
    /// tmpfs, bcachefs), so a `-F` child can sit inside a `+F` parent or root.
    pub fn supports_per_dir_casefold(&self) -> bool {
        self.per_dir_casefold
    }

    /// Whether probing subdirectories can ever reveal a different case rule
    /// than the root (either a per-directory casefold filesystem, or a root
    /// whose own case probe was inconclusive `may_fold_case`).
    pub fn can_probe_subdirs(&self) -> bool {
        if self.per_dir_casefold || self.names.may_fold_case {
            return true;
        }
        #[cfg(any(test, feature = "test-seams"))]
        if self
            .dir_probe_overrides
            .lock()
            .ok()
            .is_some_and(|overrides| !overrides.is_empty())
        {
            return true;
        }
        self.dir_probes
            .lock()
            .ok()
            .is_some_and(|cache| !cache.is_empty())
    }

    /// Clear cached per-directory case-folding probes so subsequent phases
    /// re-probe directories whose flags or identities may have changed across
    /// a pause point or long-running operation.
    pub fn clear_dir_probes(&self) {
        if let Ok(mut cache) = self.dir_probes.lock() {
            cache.clear();
        }
    }

    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn set_per_dir_casefold_root_for_test(&mut self, root_folds: bool) {
        self.per_dir_casefold = true;
        self.names.case_insensitive = root_folds;
    }

    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn set_dir_folds_for_test(&self, rel_dir: &str, folds: bool) {
        let sem = if folds {
            checkpoint_fs::NameSemantics {
                case_insensitive: true,
                ..checkpoint_fs::NameSemantics::default()
            }
        } else {
            checkpoint_fs::NameSemantics::default()
        };
        if let Ok(mut overrides) = self.dir_probe_overrides.lock() {
            overrides.insert(
                rel_dir.to_string(),
                checkpoint_fs::DirSemanticsProbe::Dir(sem),
            );
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn set_dir_folds(&self, rel_dir: &str, folds: bool) {
        self.set_dir_folds_for_test(rel_dir, folds);
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn seed_stale_dir_probe(&self, rel_dir: &str, folds: bool) {
        let sem = if folds {
            checkpoint_fs::NameSemantics {
                case_insensitive: true,
                ..checkpoint_fs::NameSemantics::default()
            }
        } else {
            checkpoint_fs::NameSemantics::default()
        };
        if let Ok(mut cache) = self.dir_probes.lock() {
            cache.insert(
                rel_dir.to_string(),
                checkpoint_fs::DirSemanticsProbe::Dir(sem),
            );
        }
    }

    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn probed_dir_count(&self) -> usize {
        self.dir_probes.lock().map_or(0, |cache| cache.len())
    }

    fn lookup_dir_probe(&self, rel_dir: &str) -> Option<checkpoint_fs::DirSemanticsProbe> {
        #[cfg(any(test, feature = "test-seams"))]
        if let Ok(overrides) = self.dir_probe_overrides.lock() {
            if let Some(&known) = overrides.get(rel_dir) {
                return Some(known);
            }
        }
        self.dir_probes
            .lock()
            .ok()
            .and_then(|cache| cache.get(rel_dir).copied())
    }

    fn probe_dir_cached(&self, rel_dir: &str) -> checkpoint_fs::DirSemanticsProbe {
        if let Some(known) = self.lookup_dir_probe(rel_dir) {
            return known;
        }
        let probe = self.rooted.probe_dir_name_semantics(rel_dir);
        if let Ok(mut cache) = self.dir_probes.lock() {
            cache.insert(rel_dir.to_string(), probe);
        }
        probe
    }

    /// Does the existing directory `rel_dir` (root-relative, `/`-separated;
    /// the root when empty) open names in another case? Fail-closed for
    /// boundaries and conservative name resolution: unreadable directories
    /// report `true`, while a proven `-F` directory inside a `+F` ext4 root
    /// reports `false`.
    pub fn dir_folds(&self, rel_dir: &str) -> bool {
        if let Some(known) = self.lookup_dir_probe(rel_dir) {
            return known.folds_boundaries();
        }
        if rel_dir.is_empty() || !self.per_dir_casefold {
            return self.names.folds_boundaries();
        }
        self.probe_dir_cached(rel_dir).folds_boundaries()
    }

    /// Is the directory `rel_dir` (root-relative, `""` for the root) PROVEN to
    /// fold case? Never fails open on `uncertain`, `may_fold_case`, `STRICTEST`,
    /// absent paths, or unreadable errors. Used by destination matching and
    /// outcome verification so deletes and verify never widen on uncertainty.
    pub fn dir_proven_folds(&self, rel_dir: &str) -> bool {
        if let Some(known) = self.lookup_dir_probe(rel_dir) {
            return known.is_proven_case_insensitive();
        }
        if rel_dir.is_empty() {
            return self.names.is_proven_case_insensitive();
        }
        if !self.per_dir_casefold && !self.names.may_fold_case {
            return self.names.is_proven_case_insensitive();
        }
        self.probe_dir_cached(rel_dir).is_proven_case_insensitive()
    }

    /// Is `rel_dir` — or, when `rel_dir` does not yet exist as a directory on
    /// disk, the nearest existing ancestor from which a newly created `rel_dir`
    /// inherits its casefold flag — proven to fold case?
    ///
    /// Stops at an existing `-F` directory (never inherits folding across a
    /// case-sensitive child) and never fails open on `Unreadable`.
    pub fn dir_or_nearest_ancestor_proven_folds(&self, rel_dir: &str) -> bool {
        let mut cur = rel_dir.trim_matches('/');
        loop {
            if let Some(known) = self.lookup_dir_probe(cur) {
                match known {
                    checkpoint_fs::DirSemanticsProbe::Dir(sem) => {
                        return sem.is_proven_case_insensitive();
                    }
                    checkpoint_fs::DirSemanticsProbe::Unreadable => return false,
                    checkpoint_fs::DirSemanticsProbe::NotDir => {}
                }
            } else if cur.is_empty() || (!self.per_dir_casefold && !self.names.may_fold_case) {
                return self.names.is_proven_case_insensitive();
            } else {
                match self.probe_dir_cached(cur) {
                    checkpoint_fs::DirSemanticsProbe::Dir(sem) => {
                        return sem.is_proven_case_insensitive();
                    }
                    checkpoint_fs::DirSemanticsProbe::Unreadable => return false,
                    checkpoint_fs::DirSemanticsProbe::NotDir => {}
                }
            }
            if cur.is_empty() {
                return false;
            }
            cur = cur.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    /// True when `a` and `b` name the same path under this destination's
    /// per-directory proven folding rule.
    pub(crate) fn paths_fold_equal(&self, a: &str, b: &str) -> bool {
        paths_fold_equal_with(a, b, |dir| self.dir_proven_folds(dir))
    }

    /// Does any EXISTING ancestor directory of `rel` fold boundaries? Fail-
    /// closed for `BoundaryPolicy` and `resolve.rs`; asked only when a path's
    /// boundary status actually differs by case.
    pub fn folds_under(&self, rel: &str) -> bool {
        if self.names.folds_boundaries() {
            return true;
        }
        if !self.can_probe_subdirs() {
            return false;
        }
        let rel = rel.trim_matches('/');
        let Some((parent, _)) = rel.rsplit_once('/') else {
            return false;
        };
        let mut dir = String::new();
        for part in parent.split('/') {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(part);
            match self.probe_dir_cached(&dir) {
                checkpoint_fs::DirSemanticsProbe::Dir(sem) => {
                    if sem.folds_boundaries() {
                        return true;
                    }
                }
                checkpoint_fs::DirSemanticsProbe::NotDir => return false,
                checkpoint_fs::DirSemanticsProbe::Unreadable => return true,
            }
        }
        false
    }

    /// The REAL root this authority resolves to.
    pub fn root_real(&self) -> &Path {
        &self.root_real
    }

    /// Read the rescue through the held directory and its restore boundaries.
    pub fn capture_rescue_files<S: checkpoint_capture::CaptureSink>(
        &self,
        request: checkpoint_capture::CaptureRequest,
        required: &[&str],
        sink: &mut S,
    ) -> Result<checkpoint_capture::payload::CaptureOutcome, CheckpointError> {
        self.capture_rescue_files_with_effective_scope(request, None, required, sink)
    }

    /// Read the rescue through the held directory, persisting
    /// `request.scope_selectors` as `scope.selectors` while walking the
    /// widened `effective_selectors` (and recording them under
    /// `scope.resolved_selectors` when they differ).
    pub fn capture_rescue_files_with_effective_scope<S: checkpoint_capture::CaptureSink>(
        &self,
        mut request: checkpoint_capture::CaptureRequest,
        effective_selectors: Option<&[String]>,
        required: &[&str],
        sink: &mut S,
    ) -> Result<checkpoint_capture::payload::CaptureOutcome, CheckpointError> {
        if !required.is_empty() {
            let ignore = match request.ignore.take() {
                Some(ignore) => ignore,
                None => checkpoint_capture::ignore::read_ignore(&self.rooted)?,
            };
            request.ignore = Some(if ignore.patterns().is_empty() {
                ignore
            } else {
                ignore.with_required_paths(required)
            });
        }
        request.scope_selectors =
            checkpoint_capture::payload::normalize_scope_selectors(request.scope_selectors)?;
        let effective = match effective_selectors {
            Some(selectors) => {
                checkpoint_capture::payload::normalize_scope_selectors(Some(selectors.to_vec()))?
            }
            None => None,
        };
        let walk_selectors = effective.as_deref().or(request.scope_selectors.as_deref());
        let resolved = walk_selectors
            .map(|selectors| {
                let mut resolved = Vec::new();
                for path in self.resolve_restore_scope(selectors)? {
                    if !resolved.contains(&path) {
                        resolved.push(path);
                    }
                }
                Ok::<_, CheckpointError>(resolved)
            })
            .transpose()?;
        checkpoint_capture::payload::capture_files_for_restore(
            self.root_real(),
            &self.rooted,
            request,
            sink,
            &(),
            self.apfs_boundary_names(),
            resolved.as_deref(),
        )
    }

    /// Re-read a file for rescue object publication without exposing mutation.
    pub fn read_rescue_file(
        &self,
        path: &str,
        budget: checkpoint_fs::ByteBudget,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        self.rooted.read_file_bounded(path, budget)
    }

    /// The OWNED handle — the ONLY route to mutation. Crate-internal.
    pub(crate) fn rooted(&self) -> &PlatformRootedDir {
        &self.rooted
    }

    /// THE EFFECT DOOR (crate-private): one constructive effect through THE
    /// shared engine at this authority's own witnessed site. Only this
    /// crate's orchestration can call it.
    pub(crate) fn publish_effect<S: ?Sized + BlobSource>(
        &self,
        source: &S,
        effect: &MaterializeEffect,
        guard: Option<checkpoint_fs::ExistingGuard<'_>>,
        destination_check: Option<crate::engine::DestinationCheck<'_, checkpoint_fs::PlatformDir>>,
    ) -> Result<EngineOutcome, EngineFailure> {
        crate::engine::apply_effect_guarded(
            &self.rooted,
            "",
            source,
            // The live tree is made durable before `complete` is recorded:
            // in one barrier where the platform has one, else file by file
            // here (H132).
            &CoreOptions {
                content_fsync: !checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE,
                ..CoreOptions::default()
            },
            effect,
            guard,
            destination_check,
        )
    }

    /// READ-ONLY observation doors: walking and hashing only, through the
    /// owned handle, so composition verbs plan against the SAME witnessed
    /// directory execution pins. No write or metadata-mutation operation is
    /// reachable outside this crate. Walk the tree through the owned handle.
    pub fn walk_observed(
        &self,
        boundary: &checkpoint_capture::walk::Boundary,
        ignore: &checkpoint_capture::ignore::IgnoreSet,
    ) -> Result<checkpoint_capture::walk::WalkOutput, CheckpointError> {
        checkpoint_capture::walk::walk_tree_strict_for(
            self.rooted(),
            boundary,
            ignore,
            checkpoint_capture::walk::WalkBudgets::default(),
            self.apfs_boundary_names(),
        )
        .map_err(observe_error)
    }

    /// Observe only the paths selected by the caller's traversal predicate.
    pub fn walk_observed_matching(
        &self,
        boundary: &checkpoint_capture::walk::Boundary,
        ignore: &checkpoint_capture::ignore::IgnoreSet,
        includes: &dyn Fn(&str) -> bool,
    ) -> Result<checkpoint_capture::walk::WalkOutput, CheckpointError> {
        checkpoint_capture::walk::walk_tree_strict_matching(
            self.rooted(),
            boundary,
            ignore,
            checkpoint_capture::walk::WalkBudgets::default(),
            self.apfs_boundary_names(),
            includes,
        )
        .map_err(observe_error)
    }

    /// Stream-hash one file through the owned handle.
    pub fn hash_file_observed(&self, rel: &str) -> Result<Option<String>, CheckpointError> {
        use checkpoint_fs::ByteBudget;
        Ok(self
            .rooted()
            .hash_file_streaming(rel, ByteBudget::FILES_CONTENT)?
            .map(|(_, hex)| hex))
    }
}

fn observe_error(error: CheckpointError) -> CheckpointError {
    checkpoint_format::error::refusal(
        "verbs/observe-failed",
        format!("{}: {}", error.code, error.message),
        checkpoint_format::JsonObject::new(),
    )
}

/// `is_inside_root` under `path.resolve`
/// normalization semantics: lexical normalization first, then component-wise
/// comparison against the root (a sibling-prefix trap refuses).
pub fn is_inside_root(root: &Path, target: &Path) -> bool {
    let Ok(rel) = target.strip_prefix(root) else {
        return false;
    };
    let mut depth: usize = 0;
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                depth = match depth.checked_sub(1) {
                    Some(d) => d,
                    None => return false, // escaped above the root
                };
            }
            Component::Normal(_) => depth += 1,
            Component::Prefix(_) | Component::RootDir => return false,
        }
    }
    depth > 0
}

#[cfg(test)]
mod authority_tests {
    use super::*;

    #[test]
    fn containment_is_strict_and_component_wise() {
        let root = Path::new("/work/root");
        assert!(is_inside_root(root, Path::new("/work/root/a/b.txt")));
        assert!(!is_inside_root(root, Path::new("/work/root"))); // itself
        assert!(!is_inside_root(root, Path::new("/work/rooted"))); // sibling prefix
        assert!(!is_inside_root(root, Path::new("/elsewhere/x")));
        assert!(!is_inside_root(
            root,
            Path::new("/work/root/a/../../escape")
        ));
        assert!(!is_inside_root(
            root,
            Path::new("/work/root/a/b/../../../c")
        ));
    }

    #[test]
    fn authority_resolves_symlinks_at_open() {
        let dir = std::env::temp_dir().join(format!("ckpt-restore-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, dir.join("link")).unwrap();
        let rooted = checkpoint_fs::PlatformRootedDir::open(&real).unwrap();
        let auth = LiveTreeAuthority::from_rooted(rooted, &real).unwrap();
        assert_eq!(auth.root_real(), std::fs::canonicalize(&real).unwrap());

        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let rooted2 = checkpoint_fs::PlatformRootedDir::open(&real).unwrap();
        assert!(LiveTreeAuthority::from_rooted(rooted2, &other).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// True when `a` and `b` name the same entry under a per-directory proven
/// folding rule: every component where the two spellings differ must live
/// inside a directory that is PROVEN to fold (component by component — never
/// inheriting folding across a `-F` child, and never folding on `uncertain`
/// or `may_fold_case`).
pub(crate) fn paths_fold_equal_with(
    a: &str,
    b: &str,
    mut dir_proven_folds: impl FnMut(&str) -> bool,
) -> bool {
    if a == b {
        return true;
    }
    let mut a_parts = a.split('/');
    let mut b_parts = b.split('/');
    let mut a_prefix = String::new();
    let mut b_prefix = String::new();
    loop {
        match (a_parts.next(), b_parts.next()) {
            (Some(ap), Some(bp)) => {
                if ap != bp {
                    if checkpoint_fs::ntfs::fold_for_ntfs(ap)
                        != checkpoint_fs::ntfs::fold_for_ntfs(bp)
                    {
                        return false;
                    }
                    let folds = if a_prefix == b_prefix {
                        dir_proven_folds(&a_prefix)
                    } else {
                        dir_proven_folds(&a_prefix) || dir_proven_folds(&b_prefix)
                    };
                    if !folds {
                        return false;
                    }
                }
                if !a_prefix.is_empty() {
                    a_prefix.push('/');
                    b_prefix.push('/');
                }
                a_prefix.push_str(ap);
                b_prefix.push_str(bp);
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_capture::payload::{Notice, NoticeRow};
    use checkpoint_capture::CaptureOutcome;
    use checkpoint_format::{JsonObject, JsonValue};

    fn outcome(entries: Vec<JsonValue>, notices: Vec<Notice>) -> CaptureOutcome {
        CaptureOutcome {
            payload: JsonValue::Object(JsonObject::from([("entries", JsonValue::Array(entries))])),
            notices,
        }
    }

    #[test]
    fn only_a_capture_with_no_entry_and_nothing_skipped_holds_nothing() {
        assert!(capture_holds_nothing(&outcome(vec![], vec![])));
        // One entry: something to lose.
        assert!(!capture_holds_nothing(&outcome(
            vec![JsonValue::Object(JsonObject::new())],
            vec![]
        )));
        // Nothing recorded but something the walk could not claim (an
        // unreadable file, a mount point): the directory is not known empty.
        let skipped = Notice {
            code: "files/mount-point-skipped",
            level: "notice",
            total_skipped: 1,
            rows: vec![NoticeRow {
                path: "mnt".to_string(),
                kind: "mount".to_string(),
            }],
        };
        assert!(!capture_holds_nothing(&outcome(vec![], vec![skipped])));
        // A payload that is not the expected shape proves nothing.
        let odd = CaptureOutcome {
            payload: JsonValue::Null,
            notices: vec![],
        };
        assert!(!capture_holds_nothing(&odd));
        let odd = CaptureOutcome {
            payload: JsonValue::Object(JsonObject::new()),
            notices: vec![],
        };
        assert!(!capture_holds_nothing(&odd));
    }

    #[test]
    fn the_sentinel_is_never_shown_as_a_rescue() {
        assert_eq!(rescue_ref_or_none(None), None);
        assert_eq!(
            rescue_ref_or_none(Some(NOTHING_TO_RESCUE.to_string())),
            None
        );
        assert_eq!(
            rescue_ref_or_none(Some("pre-restore-1021@1a2b3c4d".to_string())),
            Some("pre-restore-1021@1a2b3c4d".to_string())
        );
        assert_eq!(
            rescue_sentence("pre-load", Some("pre-load-1021@1a2b3c4d"), "BEFORE deleting anything"),
            "rescued the pre-load tree as checkpoint pre-load-1021@1a2b3c4d BEFORE deleting anything"
        );
        assert_eq!(
            rescue_sentence("pre-load", None, "BEFORE deleting anything"),
            "nothing the restore would replace was present, so there was nothing to rescue"
        );
    }
}
