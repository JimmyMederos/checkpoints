//! The pure reconciliation planner: `plan_reconcile(source, dest, policy)`.
//!
//! This is the Rust port of the decision logic inside
//! `src/commands/lib/files-lane.mjs` `planRestoreFiles` (lines 706–955) — the
//! "what would change if this manifest were restored onto this tree" question
//! that `files diff` (tree form), `files prove`, and the Gate-4 restore
//! executor all build on. It is deliberately *pure*: no filesystem access, no
//! store access, no policy hidden in globals. The source manifest and the
//! destination observation are both plain data.
//!
//! # Decision law carried over from the JS planner
//!
//! Per manifest entry (`src/commands/lib/files-lane.mjs:716-846`):
//!
//! - **protected at plan time** (store root, state floor, protected dir name) →
//!   `inert_by_boundary` — the manifest *claims* the path but the plan refuses
//!   to touch it (`:741-744`).
//! - **absent on disk** → `create` (`:773-785`). A missing parent directory is
//!   *not* a special case; the executor creates parents (`:774-777` comment).
//! - **file on disk, bytes differ** → `update`. Byte-truth only:
//!   `fileMatchesManifest` (`:312-332`) rehashes the destination file and
//!   compares size + sha256; metadata (including mode) can prove CHANGED but
//!   never UNCHANGED. A manifest file entry whose hash is missing or not a
//!   lowercase sha256 hex string can never match (`:316-319`) and therefore
//!   always plans `update` — the write itself will be refused downstream.
//! - **file on disk, bytes match, mode differs** → `chmod`, using the
//!   four-verdict mode comparison of `modeVerdict` (`:388-393`): `no-claim`
//!   (manifest carries no integer mode), `unenforceable` (platform cannot
//!   observe modes), `match`, `differs`. Only `differs` produces a plan row.
//! - **link on disk** → rewritten unconditionally at execute time
//!   (`files-restore.mjs:595-654`); the JS planner emits *no* row for an
//!   on-disk link (`files-lane.mjs:838-841`). The Rust plan names the rewrite
//!   (`Effect::RewriteLink`) and carries `prior_target`, closing the data gap
//!   where a retargeted link is invisible to the tree-form diff — see
//!   PLAN-NOTES.md.
//!
//! Per on-disk destination entry (`files-lane.mjs:848-892`):
//!
//! - **protected** → `protected_by_boundary` (`:853-858`). Under a scope the
//!   row is omitted entirely: the scoped restore must not even *name* paths it
//!   was not asked about (`:855-857`).
//! - **named in the manifest** → skip (`:859-861`); handled above.
//! - **scope active** → `left_alone` when the path is inside the selection,
//!   silent otherwise (`:862-870`). A scoped restore never deletes: the
//!   delete class is disarmed structurally, not by policy.
//! - **matches the manifest's captured ignore set** → `protected_by_ignore`
//!   (`:871-886`). The ignore patterns used are the ones captured *with the
//!   manifest*, never the machine's current ignore configuration
//!   (`:871-878`).
//! - **otherwise** → `delete` (`:887-891`).
//!
//! # Deliberate divergences (all classified in PLAN-NOTES.md)
//!
//! - Manifest paths are C5-validated when the manifest is constructed, so a
//!   manifest that could not have been written by a valid v1 store is refused
//!   up front instead of mid-execute (`restore/write-escape`).
//! - Destination paths that fail C5 validation are named
//!   `Conflict::Unaddressable` and are *never* planned for deletion; the JS
//!   planner would emit a `delete` row that only fails at execute time.
//! - Duplicate manifest paths are refused at construction instead of the JS
//!   manifest Map's silent last-write-wins (`files-lane.mjs:484-495`).
//! - All plan lists are sorted by (UTF-16 path order, variant rank) so the
//!   plan is deterministic; the JS lists follow readdir order, which is not
//!   contractual.
//! - The plan carries no absolute paths and no store/floor policy paths
//!   (INTERFACES.md Gate-1 pin).

use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue};

use crate::glob::{in_selection, is_ignored};
use crate::manifest::{ManifestEntry, ObservedEntry, TreeManifest, TreeObservation, MODE_MASK};
use crate::policy::{BoundaryPolicy, ReconcilePolicy};
use crate::text::utf16_cmp;

/// Kind of an on-disk entry as the plan reports it (`"file"` / `"link"`,
/// mirroring `src/commands/lib/files-lane.mjs:238-247`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedKind {
    File,
    Link,
}

impl ObservedKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Link => "link",
        }
    }
}

/// One planned effect. Mirrors the JS plan rows (`create`, `update`, `chmod`,
/// `delete`) plus the Rust-named link effects. Paths are relative to the
/// planned root, normalized forward-slash form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Write a file that is absent on disk. JS `create`
    /// (`files-lane.mjs:780-784`). `hash`/`size`/`mode` are the manifest's
    /// claims, carried uninterpreted: a missing or malformed claim is the
    /// writer's problem, not the planner's.
    CreateFile {
        path: String,
        hash: Option<String>,
        size: Option<u64>,
        mode: Option<u32>,
    },
    /// Overwrite an on-disk file or link with manifest bytes. JS `update`
    /// (`files-lane.mjs:787-804`); `prior` records what is being replaced
    /// (the JS row does not carry the prior kind — the executor discovers it
    /// via lstat at write time).
    WriteFile {
        path: String,
        hash: Option<String>,
        size: Option<u64>,
        mode: Option<u32>,
        prior: ObservedKind,
    },
    /// Bytes already match; only the mode differs. JS `chmod`
    /// (`files-lane.mjs:806-833`). The mode is the manifest claim masked with
    /// `MODE_MASK` exactly as the JS executor applies it
    /// (`files-restore.mjs:511`).
    Chmod { path: String, mode: u32 },
    /// Create a symlink that is absent on disk. The JS planner emits a plain
    /// `create` row with `target`; the Rust plan separates it so the scratch
    /// materializer can report it as unsupported without conflating it with
    /// file writes (checkpoint-fs exposes no symlink creation in Gate 1).
    CreateLink { path: String, target: String },
    /// Rewrite a symlink that exists on disk. Invisible in the JS plan (the
    /// executor rewrites every manifest link unconditionally); named here so
    /// the plan is a complete description of what the executor would do.
    /// `prior_target` preserves the information the JS tree-form diff loses.
    RewriteLink {
        path: String,
        target: String,
        prior_target: String,
    },
    /// Remove an on-disk entry the manifest does not claim. JS `delete`
    /// (`files-lane.mjs:887-891`). Never emitted for protected, ignored,
    /// out-of-selection, or unaddressable paths.
    Delete { path: String, kind: ObservedKind },
}

impl Effect {
    /// Path this effect applies to, for sorting and reporting.
    pub fn path(&self) -> &str {
        match self {
            Self::CreateFile { path, .. }
            | Self::WriteFile { path, .. }
            | Self::Chmod { path, .. }
            | Self::CreateLink { path, .. }
            | Self::RewriteLink { path, .. }
            | Self::Delete { path, .. } => path,
        }
    }

    /// Stable variant rank, the tiebreaker after path order.
    fn rank(&self) -> u8 {
        match self {
            Self::CreateFile { .. } => 0,
            Self::WriteFile { .. } => 1,
            Self::Chmod { .. } => 2,
            Self::CreateLink { .. } => 3,
            Self::RewriteLink { .. } => 4,
            Self::Delete { .. } => 5,
        }
    }
}

/// Which boundary a protected path fell inside
/// (`src/commands/lib/files-lane.mjs:637-650`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Boundary {
    /// A path segment is a protected directory name (`.git`).
    ProtectedName(String),
    /// Inside the checkpoint store root.
    CheckpointStore,
    /// Inside a state floor (session floor, runtime floor).
    StateFloor,
}

/// A non-effect plan row: something the JS planner reports in its auxiliary
/// lists (`inert_by_boundary`, `protected_by_boundary`, `protected_by_ignore`,
/// `left_alone`) or a safety row only the Rust planner emits (`NotClaimed`,
/// `Unaddressable`). Conflicts never mutate anything; they explain why a path
/// the caller might ask about is not in `effects`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conflict {
    /// The manifest claims this path but it is protected at plan time:
    /// planned nothing, left exactly as-is. JS `inert_by_boundary`
    /// (`files-lane.mjs:741-744`).
    InertByBoundary { path: String, boundary: Boundary },
    /// On disk, not in the manifest, protected: kept regardless of scope. JS
    /// `protected_by_boundary` (`files-lane.mjs:853-858`). Omitted under a
    /// scope, matching the JS rule that a scoped plan does not name paths
    /// outside its selection.
    ProtectedByBoundary { path: String, boundary: Boundary },
    /// On disk, not in the manifest, matched by the manifest's captured
    /// ignore set. JS `protected_by_ignore` (`files-lane.mjs:871-886`).
    ProtectedByIgnore { path: String, kind: ObservedKind },
    /// Inside the active selection, on disk, not claimed, not ignored: kept
    /// (deletes are disarmed under a scope). JS `left_alone`
    /// (`files-lane.mjs:862-870`).
    LeftAlone { path: String },
    /// On-disk entry of a kind no v1 manifest can claim (fifo, socket,
    /// device). The JS planner silently drops these from `readTreeManifest`;
    /// the Rust observation names them so they are never mistaken for
    /// files/links and never planned for deletion.
    NotClaimed {
        path: String,
        kind: crate::manifest::SpecialKind,
    },
    /// On-disk path that fails C5 validation (e.g. contains a colon on
    /// Linux). Unplannable: the Rust planner refuses to delete what it cannot
    /// safely name, where the JS planner would emit a `delete` row that only
    /// fails at execute time.
    Unaddressable { path: String, reason: &'static str },
}

impl Conflict {
    pub fn path(&self) -> &str {
        match self {
            Self::InertByBoundary { path, .. }
            | Self::ProtectedByBoundary { path, .. }
            | Self::ProtectedByIgnore { path, .. }
            | Self::LeftAlone { path }
            | Self::NotClaimed { path, .. }
            | Self::Unaddressable { path, .. } => path,
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::InertByBoundary { .. } => 0,
            Self::ProtectedByBoundary { .. } => 1,
            Self::ProtectedByIgnore { .. } => 2,
            Self::LeftAlone { .. } => 3,
            Self::NotClaimed { .. } => 4,
            Self::Unaddressable { .. } => 5,
        }
    }
}

/// Root-override record, mirroring the JS plan's `root_override`
/// (`files-lane.mjs:714`, set at `:731-734`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootOverride {
    pub expected_root_id: Option<String>,
    pub actual_root_id: Option<String>,
    /// `prove` when the override comes from a proof rehearsal; `null` for an
    /// operator override (`files-restore.mjs:397-400`).
    pub captured_for: Option<String>,
}

/// Plan summary with exactly the JS field meanings
/// (`files-lane.mjs:925-933`). `protected` counts only
/// `protected_by_ignore` rows — protected-boundary rows are not in the JS
/// summary and are not counted here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanSummary {
    pub creates: u64,
    pub updates: u64,
    pub chmods: u64,
    pub deletes: u64,
    pub left_alone: u64,
    pub protected: u64,
}

/// The complete reconciliation plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcilePlan {
    /// Root identity the plan was made against (the destination's observed
    /// identity), echoing the JS plan's `root_id` (`files-lane.mjs:924`).
    pub root_id: Option<String>,
    /// Present when the destination root did not match the expected identity
    /// and the policy accepted the override.
    pub root_override: Option<RootOverride>,
    /// Ignore patterns captured with the source manifest (echoed; never the
    /// machine's current configuration).
    pub ignore_patterns: Vec<String>,
    /// Everything the executor would change, sorted by (path, variant rank).
    pub effects: Vec<Effect>,
    /// Everything deliberately not changed, sorted by (path, variant rank).
    pub conflicts: Vec<Conflict>,
    pub summary: PlanSummary,
}

/// The four-verdict mode comparison, ported from `modeVerdict`
/// (`src/commands/lib/files-lane.mjs:388-393`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeVerdict {
    /// Manifest carries no integer mode claim.
    NoClaim,
    /// The platform cannot observe (or did not observe) a mode.
    Unenforceable,
    Match,
    Differs,
}

fn mode_verdict(claimed: Option<u32>, observed: Option<u32>, mode_observable: bool) -> ModeVerdict {
    let Some(claimed) = claimed else {
        return ModeVerdict::NoClaim;
    };
    if !mode_observable {
        return ModeVerdict::Unenforceable;
    }
    let Some(observed) = observed else {
        return ModeVerdict::Unenforceable;
    };
    if observed & MODE_MASK == claimed & MODE_MASK {
        ModeVerdict::Match
    } else {
        ModeVerdict::Differs
    }
}

/// Byte-truth file comparison, ported from `fileMatchesManifest`
/// (`src/commands/lib/files-lane.mjs:312-332`). Asymmetric by design: returns
/// true only when the destination file's size AND sha256 match the manifest's
/// claims; any deviation (missing/malformed claim, unreadable file, wrong
/// size, wrong bytes) means "write it".
fn file_matches(
    claimed_hash: Option<&str>,
    claimed_size: Option<u64>,
    observed_size: u64,
    observed_hash: Option<&ContentHash>,
) -> bool {
    let Some(hash) = claimed_hash else {
        return false;
    };
    // ContentHash::new enforces the /^[0-9a-f]{64}$/ shape of
    // files-lane.mjs:316-319.
    if ContentHash::new(hash).is_err() {
        return false;
    }
    if Some(observed_size) != claimed_size {
        return false;
    }
    let Some(observed_hash) = observed_hash else {
        return false;
    };
    observed_hash.as_str() == hash
}

fn sort_effects(effects: &mut [Effect]) {
    effects.sort_by(|a, b| utf16_cmp(a.path(), b.path()).then(a.rank().cmp(&b.rank())));
}

fn sort_conflicts(conflicts: &mut [Conflict]) {
    conflicts.sort_by(|a, b| utf16_cmp(a.path(), b.path()).then(a.rank().cmp(&b.rank())));
}

/// Plan the reconciliation of `source` (a captured tree manifest) onto
/// `dest` (an observed tree) under `policy`.
///
/// Pure: no I/O, deterministic, total over its inputs. Returns a refusal only
/// for plan-level mismatches the JS planner refuses on: root mismatch without
/// an override (`files/root-mismatch`) and case-folded manifest collisions on
/// a case-insensitive destination (`files/case-collision`).
pub fn plan_reconcile(
    source: &TreeManifest,
    dest: &TreeObservation,
    policy: &ReconcilePolicy,
) -> Result<ReconcilePlan, CheckpointError> {
    // --- effective scope: caller policy first, then the scope captured with
    // the manifest (files-lane.mjs:707).
    let scope: Option<&[String]> = policy.scope.as_deref().or(source.scope());
    let scoped = scope.is_some();

    // --- root identity check (files-lane.mjs:708-739).
    let expected_root_id: Option<&str> = policy.expect_root_id.as_deref().or(source.root_id());
    let actual_root_id: Option<&str> = dest.root_id.as_deref();
    let root_matches = match (expected_root_id, actual_root_id) {
        (None, _) => true,
        (Some(expected), Some(actual)) => expected == actual,
        // The JS comparison `expected !== actual` treats an unobserved
        // destination identity as a mismatch too; so do we.
        (Some(_), None) => false,
    };
    let mut root_override: Option<RootOverride> = None;
    if !root_matches {
        if !policy.accept_different_root {
            return Err(error::refusal(
                "files/root-mismatch",
                "restore target does not match the checkpoint root",
                JsonObject::from([
                    ("expected_root_id", nullable_str(expected_root_id)),
                    ("actual_root_id", nullable_str(actual_root_id)),
                    (
                        "recover",
                        JsonValue::Str(
                            "restore into the original root, or pass accept_different_root to override"
                                .to_string(),
                        ),
                    ),
                ]),
            ));
        }
        root_override = Some(RootOverride {
            expected_root_id: expected_root_id.map(str::to_string),
            actual_root_id: actual_root_id.map(str::to_string),
            captured_for: policy.root_override_captured_for.clone(),
        });
    }

    // --- case-insensitive destinations cannot hold manifest paths that fold
    // to the same name (files-lane.mjs:757-772).
    if policy.case_insensitive {
        let mut folded: Vec<(String, &str)> = source
            .entries()
            .iter()
            .map(|e| (e.path().to_lowercase(), e.path()))
            .collect();
        folded.sort_by(|a, b| a.0.cmp(&b.0));
        let mut collisions: Vec<JsonValue> = Vec::new();
        for pair in folded.windows(2) {
            if pair[0].0 == pair[1].0 {
                collisions.push(JsonValue::Object(JsonObject::from([
                    ("folded", JsonValue::Str(pair[0].0.clone())),
                    (
                        "paths",
                        JsonValue::Array(vec![
                            JsonValue::Str(pair[0].1.to_string()),
                            JsonValue::Str(pair[1].1.to_string()),
                        ]),
                    ),
                ])));
            }
        }
        if !collisions.is_empty() {
            return Err(error::refusal(
                "files/case-collision",
                "manifest contains paths that collide on a case-insensitive filesystem",
                JsonObject::from([("collisions", JsonValue::Array(collisions))]),
            ));
        }
    }

    let boundary = BoundaryPolicy::new(policy);

    let mut effects: Vec<Effect> = Vec::new();
    let mut conflicts: Vec<Conflict> = Vec::new();
    let mut summary = PlanSummary::default();

    // One path index for both passes: per-entry lookups must not scan the
    // whole observation (quadratic on large trees).
    let observed = dest.index();

    // --- pass 1: every manifest entry, in manifest order
    // (files-lane.mjs:775-846).
    for entry in source.entries() {
        let path = entry.path().to_string();

        // Protected-at-plan-time beats every other classification.
        if let Some(b) = boundary.check(&path) {
            conflicts.push(Conflict::InertByBoundary { path, boundary: b });
            continue;
        }

        match (entry, observed.get(entry.path()).copied()) {
            (
                ManifestEntry::File {
                    hash, size, mode, ..
                },
                None,
            ) => {
                summary.creates += 1;
                effects.push(Effect::CreateFile {
                    path,
                    hash: hash.clone(),
                    size: *size,
                    mode: *mode,
                });
            }
            (ManifestEntry::Link { target, .. }, None) => {
                summary.creates += 1;
                effects.push(Effect::CreateLink {
                    path,
                    target: target.clone(),
                });
            }
            (
                ManifestEntry::File {
                    hash, size, mode, ..
                },
                Some(ObservedEntry::File {
                    size: obs_size,
                    hash: obs_hash,
                    mode: obs_mode,
                    ..
                }),
            ) => {
                if !file_matches(hash.as_deref(), *size, *obs_size, obs_hash.as_ref()) {
                    summary.updates += 1;
                    effects.push(Effect::WriteFile {
                        path,
                        hash: hash.clone(),
                        size: *size,
                        mode: *mode,
                        prior: ObservedKind::File,
                    });
                } else if mode_verdict(*mode, *obs_mode, policy.mode_observable)
                    == ModeVerdict::Differs
                {
                    summary.chmods += 1;
                    // The masked claim is what the executor will apply
                    // (files-restore.mjs:511).
                    effects.push(Effect::Chmod {
                        path,
                        mode: mode.expect("Differs implies a claim") & MODE_MASK,
                    });
                }
            }
            (
                ManifestEntry::File {
                    hash, size, mode, ..
                },
                Some(ObservedEntry::Link { .. }),
            ) => {
                // A link sits where the manifest wants a file: the executor
                // removes the link and writes bytes
                // (files-restore.mjs:407-442), so this is always an update.
                summary.updates += 1;
                effects.push(Effect::WriteFile {
                    path,
                    hash: hash.clone(),
                    size: *size,
                    mode: *mode,
                    prior: ObservedKind::Link,
                });
            }
            (
                ManifestEntry::Link { target, .. },
                Some(ObservedEntry::Link { target: prior, .. }),
            ) => {
                // JS plans nothing here; the executor rewrites the link
                // unconditionally (files-restore.mjs:595-654). Named so the
                // plan describes the rewrite (and the retarget) explicitly.
                effects.push(Effect::RewriteLink {
                    path,
                    target: target.clone(),
                    prior_target: prior.clone(),
                });
            }
            (ManifestEntry::Link { target, .. }, Some(ObservedEntry::File { .. })) => {
                // A file sits where the manifest wants a link: the executor
                // unlinks the file and creates the link. Same plan row as the
                // link-on-disk case.
                effects.push(Effect::RewriteLink {
                    path,
                    target: target.clone(),
                    prior_target: String::new(),
                });
            }
        }
    }

    // --- pass 2: every observed destination entry, in sorted order.
    // The JS loop order is readdir order; pass 2 runs over a sorted path set
    // so the resulting plan is deterministic.
    let mut dest_paths: Vec<&str> = dest.entries.iter().map(|e| e.path()).collect();
    dest_paths.sort_by(|a, b| utf16_cmp(a, b));

    for rel in dest_paths {
        // Protected check comes FIRST, before manifest membership
        // (files-lane.mjs:853-858).
        if let Some(b) = boundary.check(rel) {
            if !scoped {
                conflicts.push(Conflict::ProtectedByBoundary {
                    path: rel.to_string(),
                    boundary: b,
                });
            }
            continue;
        }
        if source.contains(rel) {
            continue;
        }
        if let Some(selectors) = scope {
            // Scoped restore: deletes disarmed; in-selection strays are
            // named left_alone, out-of-selection strays are not named at all
            // (files-lane.mjs:862-870).
            if in_selection(selectors, rel) {
                summary.left_alone += 1;
                conflicts.push(Conflict::LeftAlone {
                    path: rel.to_string(),
                });
            }
            continue;
        }
        let kind = match observed.get(rel).copied() {
            Some(ObservedEntry::File { .. }) => ObservedKind::File,
            Some(ObservedEntry::Link { .. }) => ObservedKind::Link,
            None => continue,
        };
        // The ignore set captured WITH THE MANIFEST — never the machine's
        // current configuration (files-lane.mjs:871-886).
        if is_ignored(rel, source.ignore_patterns()) {
            summary.protected += 1;
            conflicts.push(Conflict::ProtectedByIgnore {
                path: rel.to_string(),
                kind,
            });
            continue;
        }
        // Never plan a delete for a path we could not safely address
        // (PLAN-NOTES.md divergence register).
        if checkpoint_fs::validate_rel_path(rel).is_err() {
            conflicts.push(Conflict::Unaddressable {
                path: rel.to_string(),
                reason: "destination path fails C5 validation",
            });
            continue;
        }
        summary.deletes += 1;
        effects.push(Effect::Delete {
            path: rel.to_string(),
            kind,
        });
    }

    // Specials are named, never planned: no manifest can claim them and no
    // planner may delete what it cannot classify.
    for special in &dest.specials {
        conflicts.push(Conflict::NotClaimed {
            path: special.path.clone(),
            kind: special.kind,
        });
    }

    sort_effects(&mut effects);
    sort_conflicts(&mut conflicts);

    Ok(ReconcilePlan {
        root_id: actual_root_id.map(str::to_string),
        root_override,
        ignore_patterns: source.ignore_patterns().to_vec(),
        effects,
        conflicts,
        summary,
    })
}

fn nullable_str(value: Option<&str>) -> JsonValue {
    match value {
        Some(v) => JsonValue::Str(v.to_string()),
        None => JsonValue::Null,
    }
}
