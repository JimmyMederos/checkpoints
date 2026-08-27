//! Hostile-store containment and bounded-read proofs.

#![cfg(unix)]

#[path = "hostile/budgets.rs"]
mod budgets;
#[path = "common/mod.rs"]
mod common;
#[path = "hostile/hardlinks.rs"]
mod hardlinks;
#[path = "hostile/malformed.rs"]
mod malformed;
#[path = "hostile/operation_budgets.rs"]
mod operation_budgets;
#[path = "hostile/output_authority.rs"]
mod output_authority;
#[path = "hostile/races.rs"]
mod races;
#[path = "hostile/support.rs"]
mod support;
#[path = "hostile/symlinks.rs"]
mod symlinks;
