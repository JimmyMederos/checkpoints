//! Crash/pause seams for kill-testing publication boundaries.
//!
//! Mirrors the JS env protocol (`src/crash-points.mjs`) so the existing torture-harness patterns carry over:
//! arming requires BOTH `CHECKPOINT_ALLOW_CRASH_POINTS=1` and
//! `CHECKPOINT_CRASH_AT=<name>`; an unknown name is a hard error. The seam
//! prints a synchronous announce marker on stdout, then aborts without
//! running destructors.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

/// Exhaustive declared list; extend only with the capability that fires it.
/// Now THE one exhaustive register: the Gate-3 verb-owned names
/// (`crate::verbs::VERB_CRASH_POINTS`) are registered here too — the
/// [`crate::verbs::crash_point`] wrapper delegates to this function for any
/// registered name, so arming/announce semantics stay byte-identical across
/// the whole surface (conductor registration, G3-CONF-D).
pub const CRASH_POINTS: &[&str] = &[
    "save:manifests-written-record-unwritten",
    "save:record-written-head-unmoved",
    // Wave-1 hardening: publication boundary granularity (GATE2-INTERFACES.md
    // §Kill/pause seams). Fired by the optional PublishOptions observer wired
    // in crate::publish — checkpoint-fs itself stays policy-free.
    "save:staging-created",
    "save:staged-synced",
    "save:parent-created",
    "save:promoted",
    "save:dest-synced",
    // Gate 3 verbs (VERB_CRASH_POINTS registration) and the journal heal.
    "rewound-save:rescue-created-head-unmoved",
    "save:head-moved-journal-unwritten",
    "fork:head-created-current-unmoved",
    "fork:head-created-journal-unwritten",
    "delete:head-removed-journal-unwritten",
    "overwrite:rescue-created-head-unmoved",
    "overwrite:head-moved-journal-unwritten",
    "journal:heal-rewritten-append-unwritten",
];

static ARMING_CHECKED: AtomicBool = AtomicBool::new(false);

/// Fire point `name`: abort the process at this exact boundary when armed.
/// In production (not armed) this is a no-op.
pub fn crash_point(name: &str) {
    if !CRASH_POINTS.contains(&name) {
        panic!("unknown crash point: {name}");
    }
    if std::env::var("CHECKPOINT_ALLOW_CRASH_POINTS").as_deref() != Ok("1") {
        return;
    }
    let Ok(target) = std::env::var("CHECKPOINT_CRASH_AT") else {
        return;
    };
    if target != name {
        return;
    }
    // Synchronous unbuffered announce before death, like the JS harness.
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "CRASH-POINT {name}");
    let _ = out.flush();
    ARMING_CHECKED.store(true, Ordering::SeqCst);
    std::process::abort();
}
