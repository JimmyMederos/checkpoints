//! checkpoint-workspace: policy, status, and lifecycle operations for Workspaces.
//!
//! Workspaces v1 makes one promise
//! before any workspace is created or reclaimed: the tool can say, for any
//! working tree, what is valuable and what is rebuildable, and it says
//! "cannot tell" rather than guess. This crate is that promise, and the
//! lifecycle built on it: everything but [`reclaim`] only looks.
//!
//! - [`classify`]: the pure core. Content policy (`.ckptignore`, protected
//!   metadata), the four classes and their tally.
//! - [`policy`]: which `.ckptignore` governs a tree: its own, else the
//!   project's.
//! - [`observe`]: the tree, through the same walk `save` uses, plus a count
//!   of what the ignore file keeps out.
//! - [`registry`]: the registry of adopted working trees and their in-tree marker.
//! - [`git`]: version-control facts from the `git` executable, or "unknown".
//! - [`saved`]: whether the store's current head already holds the project
//!   data, by reading and comparing its content.
//! - [`status`]: the three together, and the stable `--json` document.
//! - [`starter`]: the `.ckptignore` that `ckpt init` offers a new project.
//! - [`restore`]: `ws restore`, the way back from a reclaim: the rescue is
//!   verified, staged beside the target, compared with the checkpoint
//!   exactly and renamed into place without replacing anything.
//! - [`recycle`]: `ws new --recycle`, a released tree turned into a new
//!   workspace in place (rescued and proven first, then only proven bytes
//!   removed), so its build output stays warm.
//! - [`protect`]: `ckpt protect`: every Git worktree of the project registered
//!   and saved, whoever made it.
//! - [`reclaim`]: the one part that acts. `ws save` onto the workspace's own
//!   head, and `ws reclaim`: rescue, verify, move to trash, delete, record,
//!   as a resumable state machine.
//!
//! It is a library crate rather than a module of the CLI or of
//! `checkpoint-capture` because the registry, `ws save` and `ws reclaim` need
//! the same classifier without the CLI, and because it sits above capture,
//! history and reconcile (it reads the store's head) where capture cannot.

#![forbid(unsafe_code)]

pub mod activity;
pub mod classify;
pub mod create;
#[cfg(target_os = "macos")]
mod darwin;
pub mod git;
mod git_attrs;
mod git_metadata;
#[cfg(target_os = "linux")]
pub mod inventory;
pub mod observe;
pub mod policy;
pub mod protect;
#[cfg(test)]
mod real_path_tests;
pub mod reclaim;
pub mod recycle;
pub(crate) mod register;
pub mod registry;
pub mod restore;
pub mod saved;
pub mod session;
pub(crate) mod staging;
pub mod starter;
pub mod status;
mod status_identity;
pub mod verify;

pub use classify::{
    classify, CannotTell, Class, Classification, IgnoredRoot, PathVerdict, Policy, Totals,
    TreeFile, VcsView,
};
pub use git::{GitFacts, Vcs};
pub use policy::{PolicySource, ResolvedPolicy};
pub use saved::{Saved, Unsaved};
pub use starter::{write_starter, Starter};
pub use status::{workspace_status, workspace_status_against, WorkspaceStatus, STATUS_SCHEMA};
pub use status_identity::{
    says_workspace, tree_marker, workspace_store, worktree_around, TreeMarker,
};
