//! Executable snapshot for the public surface and refusal vocabulary.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn timestamp_compatibility_paths_are_byte_identical() {
    for (epoch_ms, expected) in [
        (-1, "1969-12-31T23:59:59.999Z"),
        (951_782_400_007, "2000-02-29T00:00:00.007Z"),
    ] {
        assert_eq!(checkpoint_store::iso_ms_utc(epoch_ms), expected);
        assert_eq!(checkpoint_store::init::iso_ms_utc(epoch_ms), expected);
    }
}

#[test]
fn frozen_root_surface_still_compiles() {
    #[allow(unused_imports)]
    use checkpoint_store::{
        apply_head_state, assert_reversible, assert_targets_survive, checkpoint, delete_head,
        describe_entry, fill_random_from, fork, human_age, init_store, init_store_with_probe,
        iso_ms_utc, load_head, new_kdf_settings, overwrite_head, plan_head_state,
        random_bytes_from, redo, rescue_head_name, save_prefix, undo, with_lock, write_manifest,
        ApplyReceipt, CheckpointArgs, CheckpointReceipt, CommandJournal, CreateOptions,
        DeleteReceipt, EntropySource, ForkArgs, ForkReceipt, GetrandomSource, HeadStore,
        InitAuthorityProbe, InitOutcome, InitializedStore, LaneSpec, LoadArgs, LoadReceipt,
        LockNotice, LockStamp, ManifestPublication, MintArgs, MintedRecord, MoveOptions,
        OverwriteArgs, OverwriteReceipt, PublishedReceipt, Publisher, RecordWriter, RedoReceipt,
        SaveArgs, SaveReceipt, Step, StepAction, StoreLock, UndoReceipt, DEFAULT_HEAD_NAME,
        JOURNAL_FILE, JOURNAL_HEAL_CRASH_POINT, REWIND_CONFIRM_LIMIT, UNREADABLE_LOCK_GRACE_MS,
        VERB_CRASH_POINTS,
    };

    let _ = (
        DEFAULT_HEAD_NAME,
        JOURNAL_FILE,
        JOURNAL_HEAL_CRASH_POINT,
        REWIND_CONFIRM_LIMIT,
        UNREADABLE_LOCK_GRACE_MS,
        VERB_CRASH_POINTS,
    );

    // These module paths are part of the published crate surface too.
    let _ = checkpoint_store::heads::DEFAULT_HEAD_NAME;
    let _ = checkpoint_store::init::DEFAULT_SCRYPT_N;
    let _ = checkpoint_store::journal::JOURNAL_FILE;
    let _ = checkpoint_store::lock::UNREADABLE_LOCK_GRACE_MS;
    let _ = checkpoint_store::verbs::REWIND_CONFIRM_LIMIT;
}

#[test]
fn frozen_module_surface_still_compiles() {
    #[allow(unused_imports)]
    use checkpoint_store::heads::{CreateOptions, HeadStore, MoveOptions, DEFAULT_HEAD_NAME};
    #[allow(unused_imports)]
    use checkpoint_store::init::{
        init_store, init_store_with_probe, iso_ms_utc, new_kdf_settings, InitAuthorityProbe,
        InitOutcome, InitializedStore, DEFAULT_SCRYPT_N,
    };
    #[allow(unused_imports)]
    use checkpoint_store::journal::{
        assert_reversible, describe_entry, human_age, CommandJournal, JournalKind, JournalScan,
        JOURNAL_FILE, JOURNAL_HEAL_CRASH_POINT,
    };
    #[allow(unused_imports)]
    use checkpoint_store::lane_env::{
        capture_env, no_env_key_refusal, EnvCaptureSpec, EnvProviderSpec, RawEnvEntry,
    };
    #[allow(unused_imports)]
    use checkpoint_store::lock::{
        pause_point, with_lock, LockNotice, LockStamp, StoreLock, LOCK_FILE, PAUSE_POINTS,
        UNREADABLE_LOCK_GRACE_MS,
    };
    #[allow(unused_imports)]
    use checkpoint_store::manifest::{write_manifest, LaneSpec, ManifestPublication};
    #[allow(unused_imports)]
    use checkpoint_store::publish::{
        DedupProbe, IdentityPolicy, PlatformIdentity, PublishedReceipt, Publisher,
    };
    #[allow(unused_imports)]
    use checkpoint_store::record::{MintArgs, MintedRecord, RecordWriter};
    #[allow(unused_imports)]
    use checkpoint_store::save::{
        captured_files_lane, captured_files_lane_with_notices, checkpoint, save_journey,
        save_prefix, CheckpointArgs, CheckpointReceipt, EnvJourneySpec, FilesJourneySpec,
        JourneyReceipt, Notice, SaveArgs, SaveJourney, SaveReceipt, StateJourneySpec,
    };
    #[allow(unused_imports)]
    use checkpoint_store::travel::{
        apply_head_state, assert_targets_survive, head_state_snapshot, plan_head_state, redo, undo,
        AppliedStep, ApplyReceipt, RedoReceipt, Step, StepAction, UndoReceipt,
    };
    #[allow(unused_imports)]
    use checkpoint_store::verbs::{
        delete_head, fork, load_head, overwrite_head, rescue_head_name, DeleteReceipt, ForkArgs,
        ForkReceipt, LoadArgs, LoadReceipt, OverwriteArgs, OverwriteReceipt, VerbClock,
        REWIND_CONFIRM_LIMIT, VERB_CRASH_POINTS,
    };

    let _ = checkpoint_store::seam::CRASH_POINTS;
    let _ = checkpoint_store::seam::LOAD_CRASH_POINTS;
    let _ = checkpoint_store::seam::MATERIALIZE_PAUSE_POINTS;
    let _ = checkpoint_store::seam::PAUSE_POINTS;
    let _ = checkpoint_store::seam::RESTORE_CRASH_POINTS;
    let _ = checkpoint_store::seam::crash_point;
    let _ = checkpoint_store::seam::pause_point;
}

#[test]
fn cleanup_modules_remain_private() {
    let source = source_root();
    let lib = fs::read_to_string(source.join("lib.rs")).expect("read lib.rs");
    assert_private_module(&lib, "time");

    let init = fs::read_to_string(source.join("init.rs")).expect("read init.rs");
    for module in ["authority", "config", "errors"] {
        assert_private_module(&init, module);
    }

    let save = fs::read_to_string(source.join("save.rs")).expect("read save.rs");
    for module in ["checkpoint", "journey", "prefix"] {
        assert_private_module(&save, module);
    }

    let verbs = fs::read_to_string(source.join("verbs.rs")).expect("read verbs.rs");
    for module in ["delete", "fork", "load", "mutation", "overwrite"] {
        assert_private_module(&verbs, module);
    }

    let travel = fs::read_to_string(source.join("travel.rs")).expect("read travel.rs");
    for module in ["apply", "commands", "plan"] {
        assert_private_module(&travel, module);
    }
}

#[test]
fn store_owned_refusal_snapshot_is_exact() {
    let mut files = Vec::new();
    rust_files(&source_root(), &mut files);
    let mut found = BTreeSet::new();
    for file in files {
        let source = fs::read_to_string(file).expect("read Rust source");
        for quoted in source.split('"').skip(1).step_by(2) {
            if refusal_shape(quoted) {
                found.insert(quoted.to_string());
            }
        }
    }

    let expected = BTreeSet::from([
        // Raised when a store carries broker pins (written by the broker
        // prototype archived at tag `archive/prototypes-2026-11-02` in the private archive).
        "broker/pins-unavailable",
        "cas/address-unverified",
        "cas/corrupt-object",
        "ceremony/confirmation-required",
        "cli/no-env-key",
        "env/bad-payload",
        "env/entry-not-unicode",
        // Also asserted by the streaming content-comparison unit tests.
        "files/root-inside-store",
        "fs/budget-exceeded",
        // matched (not raised) by lock reclaim/release and CAS repair when a
        // witnessed rename finds a different inode at the name
        "fs/file-identity-changed",
        "fs/removal-recovery-failed",
        "fs/root-identity-changed",
        "fs/type-mismatch",
        "gc/bad-run-id",
        "gc/cannot-assess",
        "gc/receipt-run-exists",
        "head/bad-shape",
        "head/delete-current",
        "head/delete-last",
        "head/delete-promoted",
        "head/exists",
        "head/missing",
        "head/moved",
        "head/name-alias",
        "head/name-exhausted",
        "head/rewound-save-overwrites",
        "head/workspace-mismatch",
        "journal/bad-row",
        "journal/damaged-line",
        "json/invalid-utf8",
        "json/bad-shape",
        "lane/bad-codec-version",
        "lane/bad-name",
        "lock/contended",
        "lock/custody-uncertain",
        "lock/guard-unusable",
        "lock/held",
        "lock/timeout",
        "lock/host-unavailable",
        "pack/consolidation-not-durable",
        "pack/existing-unverified",
        "random/entropy-unavailable",
        "record/bad-id",
        // matched (not raised): a refused save says how to go on without it
        "record/missing",
        "record/multi-parent-unsupported",
        "record/timeline-reserved",
        "record/unknown-parent",
        "redo/not-replayable",
        "redo/nothing-to-redo",
        "redo/stale",
        "rewind/retired-checkpoint",
        "save/bad-journal-intent",
        "save/head-required",
        "save/head-vanished",
        "save/journal-repair-uncertain",
        "save/journal-repaired",
        "save/objects-republished",
        "save/parent-not-allowed",
        "save/tree-changed",
        "store/config-unreadable",
        "store/config-unstamped",
        "store/kdf-salt-missing",
        "store/no-config",
        "store/parent-swapped",
        "store/parent-symlink",
        "store/root-symlink",
        "store/unsupported-filesystem",
        "undo/escalate-to-journal",
        "undo/nothing-to-undo",
        "upgrade/readback-failed",
        "ws/head-required",
    ])
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(found, expected);
}

fn assert_private_module(source: &str, module: &str) {
    assert!(source
        .lines()
        .any(|line| line.trim() == format!("mod {module};")));
    assert!(!source
        .lines()
        .any(|line| line.trim() == format!("pub mod {module};")));
}

fn refusal_shape(value: &str) -> bool {
    let Some((family, code)) = value.split_once('/') else {
        return false;
    };
    !family.is_empty()
        && !code.is_empty()
        && family
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch == '-')
        && code
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            // A `tests/` directory under src holds unit-test submodules
            // (split out of a `tests.rs`), which are skipped like it.
            if path.file_name().is_some_and(|name| name != "tests") {
                rust_files(&path, out);
            }
        } else if path.file_name().is_some_and(|name| name != "tests.rs")
            && path.extension().is_some_and(|extension| extension == "rs")
        {
            out.push(path);
        }
    }
}

#[test]
fn gc_surface_and_crash_vocabulary_are_exact() {
    let request = checkpoint_store::GcRequest {
        root: PathBuf::from("/store"),
        consented: false,
        project_id: None,
    };
    let _: &PathBuf = &request.root;
    let _: bool = request.consented;
    let _: &Option<String> = &request.project_id;
    let _: fn(
        checkpoint_store::GcRequest,
    ) -> Result<checkpoint_store::GcOutcome, checkpoint_format::CheckpointError> =
        checkpoint_store::garbage_collect;
    let outcome = checkpoint_store::GcOutcome {
        payload: checkpoint_format::JsonObject::new(),
        lines: Vec::new(),
    };
    assert_eq!(request.root, PathBuf::from("/store"));
    assert!(!request.consented);
    assert!(outcome.payload.is_empty());
    assert!(outcome.lines.is_empty());
    assert_eq!(
        checkpoint_store::GC_CRASH_POINTS,
        &[
            "gc:receipts-written-nothing-swept",
            "gc:records-deleted-blobs-pending",
            "gc:blob-deleted-index-unwritten",
            "gc:sweep-done-run-unclosed",
            "gc:head-decisions-written-none-closed",
            "gc:head-removed-progress-unwritten",
            "gc:overflow-row-written-run-unremoved",
            "gc:pack-replacements-durable-old-present",
            "gc:pack-old-staged-unfinished",
            "gc:pack-old-removed-rows-unwritten",
            "gc:removal-marker-created-before-swap",
            "gc:removal-marker-swapped-dir-unsynced",
        ]
    );
    for seam in checkpoint_store::GC_CRASH_POINTS {
        assert!(checkpoint_store::seam::CRASH_POINTS.contains(seam));
    }
}
