//! Atomic worktree registration for `ws new` (both paths) and `ws restore`
//! (docs/HAZARDS.md H148, H155–H166; the design is
//! `internal/design-atomic-registration-2026-11-05.md`, revisions 2 and 3).
//!
//! ckpt never runs `git worktree add` or `git worktree repair`. It builds a
//! private admin directory (P, under `<common>/ckpt-staging/<op>`) and the
//! tree in its own staging (S), both invisible to git and to everyone else;
//! creates a new branch with one create-only `git update-ref`; then makes
//! each public in one atomic step: P renamed, no-replace, to
//! `<common>/worktrees/<wid>` (A), and the tree renamed, no-replace, to the
//! target (T). Its lock (`ckpt <nonce>`) is on A until the record says
//! `ready`, and goes last, by exact content.
//!
//! The modules are kept apart on purpose (section 5): [`gitio`] interprets
//! git's answers (Yes, No, Unknown); [`admin`] makes and finds admin
//! directories; [`evidence`] gathers read-only facts; [`resume`] is the only
//! place that decides.

pub(crate) mod admin;
pub(crate) mod config;
pub(crate) mod engine;
pub(crate) mod evidence;
pub(crate) mod gitio;
pub(crate) mod resume;
