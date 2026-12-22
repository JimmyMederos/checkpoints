//! `ws status`: observe a working tree and compare it with a checkpoint.
//!
//! [`workspace_status`] walks the tree once under the project's
//! `.ckptignore`, asks git (side by side with the walk) what it tracks,
//! compares the project data with the registered workspace's own head (or
//! the store's current project head for an unmanaged tree), and returns the
//! facts. File comparisons read current bytes even when stat metadata matches.
//! Ordinary status leaves the store's historical stat cache alone. The Git
//! probe disables optional index refreshes. Configured Git clean or process
//! filters may run and write when Git rechecks files. Named-head and fixed-policy entry
//! points retain the shared comparison API's cache bookkeeping.
//!
//! # `--json` document (schema 1, stable)
//!
//! ```text
//! {
//!   "schema": 1,
//!   "root": "<absolute project root>",
//!   "store": "<store directory>",
//!   "verdict": "ok" | "cannot_tell",
//!   "classes": {
//!     "vcs_tracked":  { "files": n, "bytes": n },   // tracked by git, unmodified
//!     "project_data": { "files": n, "bytes": n },   // everything else not ignored
//!     "ignored":      { "files": n, "bytes": n,     // matched by .ckptignore
//!                       "roots": n,                 // outermost ignored paths
//!                       "largest": [ { "path", "files", "bytes" } ] },  // top 5
//!     "cannot_tell":  { "count": n,                 // unreadable or unclassifiable
//!                       "paths": [ { "path", "code" } ] }               // first 50
//!   },
//!   "protected": { "count": n, "paths": [ "<path>" ] },  // .git .jj .sl store; first 20
//!   "mounts":    { "count": n, "paths": [ "<path>" ] },  // other filesystems; not entered; first 20
//!   "vcs": { "kind": "none" }
//!        | { "kind": "unknown", "reason": "<why>" }
//!        | { "kind": "git", "toplevel": "<dir>", "branch": "<name>" | null,
//!            "detached": bool, "head": "<commit>" | null,
//!            "modified": n, "untracked": n, "unpushed": n | null,
//!            "in_progress": "merge" | "rebase" | "cherry-pick" | "revert"
//!                           | "bisect" | null },
//!   "policy": { "source": "tree" | "project" | "auto" | "none",
//!               "file": "<path>" | null, "inherited": bool,
//!               "hash": "<sha256>" | null, "patterns": n,
//!               "roots": [ { "path", "kind", "fingerprint" } ],
//!               "note": "<why>" | null, "warning": "<one line>" | null },
//!   "saved": { "state": "saved", "head": "<name>" | null, "checkpoint": "<id>" }
//!          | { "state": "unsaved", "head", "checkpoint", "paths": n,
//!              "added": n, "modified": n, "removed": n, "sample": [ "<path>" ] }
//!          | { "state": "no_store" } | { "state": "no_head" }
//!          | { "state": "cannot_tell", "reason": "<why>" },
//!   "torn_risk": null | "restarted" | "restart_unknown"
//! }
//! ```
//!
//! Notes on the numbers. `files` counts regular files and symlinks (a link is
//! recorded as itself and weighs 0 bytes); special files (fifo, socket,
//! device) are never counted as data and are listed under `cannot_tell`
//! with their kind as the code. `unpushed` is the count of commits reachable
//! from HEAD and from no remote-tracking ref (so every commit, when there are
//! none); `null` means git could not say. `modified` is repository-wide and
//! `untracked` follows git's own ignore rules; the classes above are the
//! project root's. With `vcs.kind` of `unknown` or `none`, `vcs_tracked` is
//! 0: a path is only ever called tracked on git's word.
//!
//! `policy` says what the classes above were counted under: the tree's own
//! `.ckptignore`, else the project's at the store's project root, else the
//! build output detected in the tree (each root listed in `roots`), else
//! nothing (see [`crate::policy`]). An ignore file that exists but cannot be read is a
//! `cannot_tell` path named by that file, never an empty policy.
//!
//! `torn_risk` is set for a registered workspace `ws new` made without a
//! sync and `ckpt ws verify` has not checked since, when the machine has
//! restarted since it was written (`restarted`) or that cannot be told here
//! (`restart_unknown`): a power loss may have torn a file git calls
//! unmodified (HAZARDS H168 (c)). It does not change the verdict.
//!
//! The verdict is `cannot_tell` when any path could not be read or
//! classified or when `saved.state` is `cannot_tell`; the CLI then exits 3.

use std::path::{Path, PathBuf};

use checkpoint_capture::Boundary;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{lexical_resolve, PlatformRootedDir};

use crate::classify::{classify, CannotTell, Classification, PathVerdict, Policy, Totals};
use crate::git::{self, Vcs};
use crate::observe::{observe, Walked};
use crate::policy::{self, ResolvedPolicy};
use crate::saved::{self, Saved};

/// `--json` schema version.
pub const STATUS_SCHEMA: i64 = 1;

/// How many ignored roots, protected paths and unreadable paths the JSON
/// document lists in full (the counts are always complete).
const LARGEST_IGNORED: usize = 5;
const LISTED_PROTECTED: usize = 20;
const LISTED_CANNOT_TELL: usize = 50;

/// Everything `ws status` knows.
#[derive(Debug, Clone)]
pub struct WorkspaceStatus {
    pub root: PathBuf,
    pub store: PathBuf,
    pub classification: Classification,
    pub protected: Vec<String>,
    /// The part of `protected` that lies beneath an ignored path, where the
    /// walk does not look: a nested repository's `.git`, a store, a marker.
    /// Found by the pass that measures the ignored bytes. Reclaim refuses on
    /// these: their history is neither saved nor visible.
    pub protected_in_ignored: Vec<String>,
    /// Mount points inside the tree (a bind mount, another filesystem, a
    /// container volume): not entered, not counted, never saved. Reclaim
    /// refuses a tree that has one.
    pub mounts: Vec<String>,
    /// Entries anywhere in the tree, ignored paths included, whose name is
    /// a private aside name a stopped removal or restore left (H136).
    /// Reclaim refuses a tree that has one.
    pub aside: Vec<String>,
    pub vcs: Vcs,
    pub saved: Saved,
    /// Linked Git worktrees below the root: neither this look nor any save of
    /// this tree has their files.
    pub nested_worktrees: Vec<String>,
    /// The `.ckptignore` that governed this look, and where it came from.
    pub policy: ResolvedPolicy,
    /// For a registered workspace `ws new` made without a sync: whether a
    /// power loss since may have torn a file git calls unmodified
    /// ([`crate::registry::Record::torn_risk`]). `None` otherwise, and for
    /// every look but [`workspace_status`]'s.
    pub torn_risk: Option<crate::registry::TornRisk>,
}

impl WorkspaceStatus {
    /// `true` when the observation could not be completed honestly.
    pub fn is_cannot_tell(&self) -> bool {
        self.classification.is_cannot_tell() || matches!(self.saved, Saved::CannotTell { .. })
    }

    /// The `--json` document; see the module docs for its shape.
    pub fn to_json(&self) -> JsonValue {
        let mut root = JsonObject::new();
        root.set("schema", JsonValue::Int(STATUS_SCHEMA));
        root.set("root", JsonValue::from(path_text(&self.root)));
        root.set("store", JsonValue::from(path_text(&self.store)));
        root.set(
            "verdict",
            JsonValue::from(if self.is_cannot_tell() {
                "cannot_tell"
            } else {
                "ok"
            }),
        );

        let class = &self.classification;
        let mut classes = JsonObject::new();
        classes.set("vcs_tracked", totals_json(class.vcs_tracked));
        classes.set("project_data", totals_json(class.project_data));
        let mut ignored = totals_object(class.ignored);
        ignored.set("roots", count(class.ignored_roots.len() as u64));
        ignored.set(
            "largest",
            JsonValue::Array(
                class
                    .ignored_roots
                    .iter()
                    .take(LARGEST_IGNORED)
                    .map(|row| {
                        JsonValue::Object(JsonObject::from([
                            ("path", JsonValue::from(row.path.as_str())),
                            ("files", count(row.files)),
                            ("bytes", count(row.bytes)),
                        ]))
                    })
                    .collect(),
            ),
        );
        classes.set("ignored", JsonValue::Object(ignored));
        classes.set(
            "cannot_tell",
            JsonValue::Object(JsonObject::from([
                ("count", count(class.cannot_tell.len() as u64)),
                (
                    "paths",
                    JsonValue::Array(
                        class
                            .cannot_tell
                            .iter()
                            .take(LISTED_CANNOT_TELL)
                            .map(|row| {
                                JsonValue::Object(JsonObject::from([
                                    ("path", JsonValue::from(row.path.as_str())),
                                    ("code", JsonValue::from(row.code.as_str())),
                                ]))
                            })
                            .collect(),
                    ),
                ),
            ])),
        );
        root.set("classes", JsonValue::Object(classes));

        root.set(
            "protected",
            JsonValue::Object(JsonObject::from([
                ("count", count(self.protected.len() as u64)),
                (
                    "paths",
                    JsonValue::Array(
                        self.protected
                            .iter()
                            .take(LISTED_PROTECTED)
                            .map(|path| JsonValue::from(path.as_str()))
                            .collect(),
                    ),
                ),
            ])),
        );
        root.set(
            "mounts",
            JsonValue::Object(JsonObject::from([
                ("count", count(self.mounts.len() as u64)),
                (
                    "paths",
                    JsonValue::Array(
                        self.mounts
                            .iter()
                            .take(LISTED_PROTECTED)
                            .map(|path| JsonValue::from(path.as_str()))
                            .collect(),
                    ),
                ),
            ])),
        );
        root.set("vcs", vcs_json(&self.vcs));
        root.set("saved", saved_json(&self.saved));
        root.set("policy", self.policy.to_json());
        root.set(
            "torn_risk",
            self.torn_risk
                .map_or(JsonValue::Null, |risk| JsonValue::from(risk.word())),
        );
        JsonValue::Object(root)
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

fn totals_object(totals: Totals) -> JsonObject {
    JsonObject::from([
        ("files", count(totals.files)),
        ("bytes", count(totals.bytes)),
    ])
}

fn totals_json(totals: Totals) -> JsonValue {
    JsonValue::Object(totals_object(totals))
}

fn optional(text: Option<&str>) -> JsonValue {
    text.map_or(JsonValue::Null, JsonValue::from)
}

fn vcs_json(vcs: &Vcs) -> JsonValue {
    let mut out = JsonObject::new();
    match vcs {
        Vcs::None => out.set("kind", JsonValue::from("none")),
        Vcs::Unknown { reason } => {
            out.set("kind", JsonValue::from("unknown"));
            out.set("reason", JsonValue::from(reason.as_str()));
        }
        Vcs::Git(git) => {
            out.set("kind", JsonValue::from("git"));
            out.set("toplevel", JsonValue::from(git.toplevel.as_str()));
            out.set("branch", optional(git.branch.as_deref()));
            out.set("detached", JsonValue::Bool(git.detached));
            out.set("head", optional(git.head.as_deref()));
            out.set("modified", count(git.modified));
            out.set("untracked", count(git.untracked));
            out.set("unpushed", git.unpushed.map_or(JsonValue::Null, count));
            out.set("in_progress", optional(git.in_progress));
        }
    }
    JsonValue::Object(out)
}

fn saved_json(saved: &Saved) -> JsonValue {
    let mut out = JsonObject::new();
    match saved {
        Saved::NoStore => out.set("state", JsonValue::from("no_store")),
        Saved::NoHead => out.set("state", JsonValue::from("no_head")),
        Saved::Saved { head, checkpoint } => {
            out.set("state", JsonValue::from("saved"));
            out.set("head", optional(head.as_deref()));
            out.set("checkpoint", JsonValue::from(checkpoint.as_str()));
        }
        Saved::Unsaved(unsaved) => {
            out.set("state", JsonValue::from("unsaved"));
            out.set("head", optional(unsaved.head.as_deref()));
            out.set("checkpoint", JsonValue::from(unsaved.checkpoint.as_str()));
            out.set("paths", count(unsaved.paths()));
            out.set("added", count(unsaved.added));
            out.set("modified", count(unsaved.modified));
            out.set("removed", count(unsaved.removed));
            out.set(
                "sample",
                JsonValue::Array(
                    unsaved
                        .sample
                        .iter()
                        .map(|path| JsonValue::from(path.as_str()))
                        .collect(),
                ),
            );
        }
        Saved::CannotTell { reason } => {
            out.set("state", JsonValue::from("cannot_tell"));
            out.set("reason", JsonValue::from(reason.as_str()));
        }
    }
    JsonValue::Object(out)
}

/// Look at the working tree at `root` and say what it holds.
///
/// `store_root` is the Checkpoints store to compare with. It is also kept
/// out of the project data when it lives inside the root.
///
/// Typed refusals: the root cannot be opened as a directory, or the walk
/// exceeded its budget (`files/walk-budget-exceeded`). An unreadable path or
/// ignore file is not a refusal; it is the `cannot_tell` verdict, named.
/// Historical stat hints are neither loaded nor maintained by this entry point.
/// Registered trees must have an agreeing marker and ready registry record;
/// identity disagreement refuses instead of falling back to the project head.
/// An adopted tree with no workspace save reports `no_head`.
pub fn workspace_status(
    root: &Path,
    store_root: &Path,
) -> Result<WorkspaceStatus, CheckpointError> {
    let record = crate::status_identity::registered(root, store_root)?;
    let head = record.as_ref().map(|record| record.workspace_id.as_str());
    let mut status = workspace_status_impl(root, store_root, head, None, false, true)?;
    status.torn_risk = record.as_ref().and_then(crate::registry::Record::torn_risk);
    // What was compared matches, but not everything here was compared.
    if let (Saved::Saved { .. }, [first, ..]) = (&status.saved, &status.nested_worktrees[..]) {
        status.saved = Saved::CannotTell {
            reason: format!(
                "everything else is saved, but {} Git worktree(s) in this tree are not part of \
                 its saves, first {first}; save each on its own with `ckpt ws adopt <path>` once \
                 and then `ckpt ws save <path>`",
                status.nested_worktrees.len()
            ),
        };
    }
    Ok(status)
}

/// [`workspace_status`] comparing with the store's head named `head` (a
/// workspace's own save line) instead of the current one.
/// Retains historical stat-cache bookkeeping, even for the current unnamed head.
pub fn workspace_status_against(
    root: &Path,
    store_root: &Path,
    head: Option<&str>,
) -> Result<WorkspaceStatus, CheckpointError> {
    workspace_status_under(root, store_root, head, None)
}

/// [`workspace_status_against`] under a policy already resolved (`Some`)
/// instead of resolving one from `root`: a reclaim looks at the tree again
/// after it moved into the trash, and must count and classify it under the
/// policy the run began with, inherited or not.
pub fn workspace_status_under(
    root: &Path,
    store_root: &Path,
    head: Option<&str>,
    fixed: Option<&ResolvedPolicy>,
) -> Result<WorkspaceStatus, CheckpointError> {
    workspace_status_impl(root, store_root, head, fixed, true, true)
}

/// [`workspace_status_against`] counting the files beneath the ignored roots
/// by name only ([`crate::observe::observe_names`]): their bytes are not
/// measured. A recycle keeps that output where it is, so only its names
/// matter to it.
pub fn workspace_status_names(
    root: &Path,
    store_root: &Path,
    head: Option<&str>,
) -> Result<WorkspaceStatus, CheckpointError> {
    workspace_status_impl(root, store_root, head, None, true, false)
}

fn workspace_status_impl(
    root: &Path,
    store_root: &Path,
    head: Option<&str>,
    fixed: Option<&ResolvedPolicy>,
    use_stat_cache: bool,
    sizes: bool,
) -> Result<WorkspaceStatus, CheckpointError> {
    let root = lexical_resolve(root);
    let store_root = lexical_resolve(store_root);
    let rooted = PlatformRootedDir::open(&root)?;
    let boundary = Boundary::new(&root).with_store_root(&store_root);

    let resolution = match fixed {
        Some(fixed) => Ok(fixed.clone()),
        None => policy::resolve_in(&rooted, &root, &store_root),
    };
    let (resolved, ignore_unreadable) = match resolution {
        Ok(resolved) => (resolved, None),
        Err(err) => (
            ResolvedPolicy::none_because(format!("{} could not be read", err.path)),
            Some(CannotTell {
                path: err.path,
                code: err.code,
            }),
        ),
    };
    let policy = Policy {
        ignore: resolved.ignore.clone(),
        boundary,
    };
    let protected_by_policy = |rel: &str| policy.verdict(rel) == PathVerdict::Protected;

    // git, and the store's head with its manifest, are read beside the
    // walk: each is the slowest single step on a large tree and none of
    // them needs the others.
    let (walked, vcs, loaded) = std::thread::scope(|scope| {
        let vcs = scope.spawn(|| git::probe(&root, &protected_by_policy));
        let loaded = scope.spawn(|| saved::load_head_named(&store_root, head));
        let walked = if ignore_unreadable.is_some() {
            Ok(Walked::default())
        } else if sizes {
            observe(&rooted, &root, &policy)
        } else {
            crate::observe::observe_names(&rooted, &root, &policy)
        };
        (
            walked,
            vcs.join().unwrap_or_else(|_| Vcs::Unknown {
                reason: "the git probe panicked".to_string(),
            }),
            loaded.join().unwrap_or_else(|_| {
                saved::Loaded::Answer(Saved::CannotTell {
                    reason: "reading the store's head panicked".to_string(),
                })
            }),
        )
    });
    let mut walked = walked?;

    // Without a readable ignore file nothing can be classified: say so and
    // stop, rather than count ignored build output as project data.
    if let Some(unreadable) = ignore_unreadable {
        let classification = classify(&[], None, Vec::new(), vec![unreadable]);
        return Ok(WorkspaceStatus {
            root,
            store: store_root,
            classification,
            protected: Vec::new(),
            protected_in_ignored: Vec::new(),
            mounts: Vec::new(),
            aside: Vec::new(),
            vcs,
            saved: Saved::CannotTell {
                reason: "the ignore file could not be read".to_string(),
            },
            nested_worktrees: walked.nested_worktrees,
            policy: resolved,
            torn_risk: None,
        });
    }

    let (saved, unreadable_files) = saved::check_with_stat_cache(
        loaded,
        use_stat_cache.then_some(store_root.as_path()),
        &root,
        &rooted,
        &walked.entries,
        &policy,
        walked.cannot_tell.len(),
    );
    // A file whose bytes cannot be read is not project data anyone can
    // rescue: it moves to cannot-tell with the code that says why.
    if !unreadable_files.is_empty() {
        // real-path: both rows are tree-relative, spelled by the same walk.
        walked
            .entries
            .retain(|entry| !unreadable_files.iter().any(|row| row.path == entry.path));
        walked.cannot_tell.extend(unreadable_files);
    }

    let view = match &vcs {
        Vcs::Git(facts) => Some(&facts.view),
        _ => None,
    };
    let aside = crate::observe::aside_names(&root, &walked, false);
    let files = walked.files();
    let classification = classify(&files, view, walked.ignored_roots, walked.cannot_tell);
    let protected_in_ignored = walked.protected_in_ignored.clone();
    walked
        .protected
        .extend(protected_in_ignored.iter().cloned());
    walked
        .protected
        .sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a, b));
    Ok(WorkspaceStatus {
        root,
        store: store_root,
        classification,
        protected: walked.protected,
        protected_in_ignored,
        mounts: walked.mounts,
        aside,
        vcs,
        saved,
        nested_worktrees: walked.nested_worktrees,
        policy: resolved,
        torn_risk: None,
    })
}
