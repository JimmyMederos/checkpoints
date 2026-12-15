//! `ckpt ws reclaim <name>` on Windows, through the compiled binary: what
//! Windows does differently, and what must hold all the same (docs/HAZARDS.md
//! W7, W39 to W42). The cases both systems share run from
//! `ws_reclaim_safety.rs`, `ws_reclaim_crash.rs`, `ws_reclaim_lock.rs`,
//! `ws_reclaim_trash_restore.rs` and `cli/ws_reclaim.rs`.
//!
//! - `in_use`: a program that uses the tree is named, and the tree is left
//!   whole and in place.
//! - `refused`: what a removal could only refuse half way refuses in the plan.
//! - `complete`: what is removed and what is not, and the files come back.
//! - `stopped`: stopped anywhere, the tree or its rescue is whole, and the
//!   next run finishes.

#![cfg(windows)]
#![allow(dead_code)]

#[path = "../../checkpoint-fs/tests/support/bindlink.rs"]
mod bindlink;
#[path = "windows_common/finish.rs"]
mod finish;
#[path = "../../checkpoint-fs/tests/support/holder.rs"]
mod holder;
#[path = "windows_common/world.rs"]
mod world;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "ws_reclaim_windows/complete.rs"]
mod complete;
#[path = "ws_reclaim_windows/in_use.rs"]
mod in_use;
#[path = "ws_reclaim_windows/refused.rs"]
mod refused;
#[path = "ws_reclaim_windows/stopped.rs"]
mod stopped;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::JsonValue;
use world::*;
use ws_sandbox::{get, git, json, text, trash_of, write, Out, Sandbox};

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}
