//! Real-process kill proofs for `ckpt ws new --recycle` (docs/HAZARDS.md
//! H151).
//!
//! Every seam in `checkpoint_format::seam::WS_RECYCLE_CRASH_POINTS` is armed
//! in a child `ckpt`, which is killed there. A cold reader then finds the old
//! workspace `recycling` (or, at the last seam, `recycled`) and the new one
//! `creating`; before the clearing the tree is exactly as the agent left it.
//! `--continue` finishes it into the exact new tree (git's checkout of the
//! commit outside the carried build output, a clean `git status`, git's own
//! index), and the previous agent's files come back whole from `ws restore
//! --to`: no byte the rescue does not hold was removed at any seam.
//! `--abandon` before the clearing puts the old workspace back as it was;
//! after it, it keeps the rescue and leaves the tree standing. The executed
//! set is asserted equal to the declared slice.
//!
//! On Linux it needs passwordless sudo for `--sudo-scan` (see `ws_recycle.rs`).
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/recycle_support.rs"]
mod recycle;
#[path = "cli/recycle_os.rs"]
mod recycle_os;
#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
use std::path::Path;

use recycle::{assert_exact, assert_rescued, ck, kill, old_id, rev, setup, state_of};
use recycle_os::{identity, sudo_ok, Sitting};
use support::{snapshot, text, write, Entry, World};

#[path = "ws_recycle_crash/copied.rs"]
mod copied;
#[path = "ws_recycle_crash/moved.rs"]
mod moved;
#[path = "ws_recycle_crash/rescue_save.rs"]
mod rescue_save;
#[path = "ws_recycle_crash/restored.rs"]
mod restored;
#[path = "ws_recycle_crash/review.rs"]
mod review;
#[path = "ws_recycle_crash/review_r4.rs"]
mod review_r4;
#[path = "ws_recycle_crash/seams.rs"]
mod seams;
#[path = "ws_recycle_crash/staging.rs"]
mod staging;
#[path = "ws_recycle_crash/times.rs"]
mod times;
