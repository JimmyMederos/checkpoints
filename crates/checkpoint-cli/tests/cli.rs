//! End-to-end tests for the ckpt binary against the committed conformance corpus.

#[path = "cli/diff.rs"]
mod diff;
#[path = "cli/file_verbs.rs"]
mod file_verbs;
#[path = "cli/gc.rs"]
mod gc;
#[path = "cli/general.rs"]
mod general;
#[path = "cli/head_verbs.rs"]
mod head_verbs;
#[path = "cli/init.rs"]
mod init;
#[path = "cli/init_starter.rs"]
mod init_starter;
#[path = "cli/json_errors.rs"]
mod json_errors;
#[path = "cli/key_routes.rs"]
mod key_routes;
#[path = "cli/prove.rs"]
mod prove;
#[path = "cli/restore.rs"]
mod restore;
#[path = "cli/save_unchanged.rs"]
mod save_unchanged;
#[path = "cli/size_report.rs"]
mod size_report;
#[path = "cli/support.rs"]
mod support;
#[path = "cli/travel_verbs.rs"]
mod travel_verbs;
#[cfg(target_os = "linux")]
#[path = "cli/ws_policy.rs"]
mod ws_policy;
#[cfg(target_os = "linux")]
#[path = "cli/ws_reclaim.rs"]
mod ws_reclaim;
// The ws_* modules drive `ckpt ws ...`, which refuses on Windows (see
// tests/windows_scope.rs for that refusal).
#[cfg(not(windows))]
#[path = "cli/ws_registry.rs"]
mod ws_registry;
#[cfg(target_os = "linux")]
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;
#[cfg(not(windows))]
#[path = "cli/ws_status.rs"]
mod ws_status;
