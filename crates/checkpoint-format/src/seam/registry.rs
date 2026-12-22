//! The crash points of what changes the workspace registry alone.

/// The `ws adopt` slice of [`super::CRASH_POINTS`], proven through the compiled
/// binary in `crates/checkpoint-cli/tests/ws_adopt_crash.rs`: the next
/// `ws adopt` of the folder finishes, and there is one workspace.
pub const WS_ADOPT_CRASH_POINTS: &[&str] = &[
    "ws-adopt:marked-unrecorded",
    "ws-adopt:marker-repaired-record-untouched",
    "ws-adopt:recorded-unexcluded",
    "ws-adopt:identified-unrecorded",
    "ws-adopt:old-settled-new-unrecorded",
];

/// The `protect` slice of [`super::CRASH_POINTS`], proven through the compiled binary in
/// `crates/checkpoint-cli/tests/protect_crash.rs`: the next run finishes.
pub const PROTECT_CRASH_POINTS: &[&str] = &[
    "protect:registered-unsaved",
    "protect:done-status-unwritten",
];

/// The `ws forget` slice of [`super::CRASH_POINTS`], proven through the compiled binary
/// in `crates/checkpoint-cli/tests/ws_copied_project/forget.rs`: the record is there whole or it
/// is gone, and running the command again finishes.
pub const WS_FORGET_CRASH_POINTS: &[&str] = &[
    "ws-forget:judged-record-standing",
    "ws-forget:record-removed",
];
