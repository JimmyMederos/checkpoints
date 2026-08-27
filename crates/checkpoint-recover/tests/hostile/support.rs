//! Hostile-store tests for the containment + bounded-read correction (Gate 1
//! fourth-audit P0): the store is acquired once under rooted filesystem
//! authority, so a symlink ANYWHERE in the store-side path (`records/`, a
//! shard, a record file, `objects/`, an object shard, a manifest, a content
//! blob) fails typed and is NEVER followed, a malformed content address is a
//! typed refusal before any path is constructed, and every read is bounded
//! by its calibrated F-6 role budget.
//!
//! Every symlink test PROVES the containment: the real bytes live ONLY in a
//! sentinel OUTSIDE the store root, so a read that followed the symlink
//! would emit sentinel bytes (listed, receipted, or written under `--out`).
//! The assertions catch that — and confirm the process refuses/errors
//! instead. Stores are hand-built with the crate's test-support helpers; no
//! engine code participates.

use std::path::Path;
use std::process::Command;

use super::common::{put_blob, put_manifest, put_record, record_json, TempDir};

pub(super) const ID: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff6666aaaa1111bbbb2222";
/// Marker bytes that exist ONLY outside the store root. Any appearance of
/// this string in tool output proves a symlink was followed.
pub(super) const SENTINEL: &str = "SENTINEL-ONLY-BYTES-OUTSIDE-STORE";

pub(super) const RECORD_BUDGET: usize = 4 * 1024 * 1024;
pub(super) const MANIFEST_BUDGET: usize = 256 * 1024 * 1024;
pub(super) const CONTENT_BUDGET: usize = 256 * 1024 * 1024;

/// Run the real binary; the budget override env var is always scrubbed
/// unless a test hands one in, so the process environment cannot leak a
/// policy into a run.
pub(super) fn run_bin(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_checkpoint-recover"));
    command
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// A store with one checkpoint whose manifest lists `readme.md` and
/// `src/nested/deep.txt` (sizes and hashes real). Returns the temp dir and
/// the manifest hash.
pub(super) fn build_store() -> (TempDir, String) {
    let dir = TempDir::new("hostile-store");
    let store = dir.path().join(".checkpoints");
    let readme = put_blob(&store, b"top level\n");
    let deep = put_blob(&store, b"deep content\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{readme}\",\"mode\":420}},{{\"path\":\"src/nested/deep.txt\",\"kind\":\"file\",\"size\":13,\"hash\":\"{deep}\",\"mode\":493}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));
    (dir, manifest)
}

pub(super) fn store_args(store: &Path) -> Vec<String> {
    vec!["--store".to_string(), store.display().to_string()]
}

/// A record JSON with the sentinel marker as its `ts`, so a followed link
/// shows up in `--list` output.
pub(super) fn sentinel_record_json() -> String {
    format!("{{\"ts\":\"{SENTINEL}\",\"lanes\":{{}},\"short_serial\":\"9999\"}}")
}

/// Assert the sentinel marker appears NOWHERE in what the tool emitted.
pub(super) fn assert_never_served(stdout: &str, stderr: &str) {
    assert!(
        !stdout.contains(SENTINEL) && !stderr.contains(SENTINEL),
        "sentinel bytes escaped the store root\nstdout: {stdout}\nstderr: {stderr}"
    );
}
