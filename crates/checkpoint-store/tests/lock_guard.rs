//! The guard's edges: how long anything waits for it, what a failed release
//! does to the verb's work, what a claim leaves behind when it cannot take
//! it, and what an unusable `lock.guard` says.
#![cfg(unix)]

use std::fs::File;
use std::time::{Duration, Instant};

use checkpoint_store::{take_late_warnings, with_lock, StoreLock};

fn temp_root(tag: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!("ckpt-lock-guard-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    checkpoint_testdir::TestDir::adopt(dir)
}

/// Hold the store's guard the way a busy writer would: its OS lock, for as
/// long as the returned file lives.
fn hold_guard(root: &std::path::Path) -> File {
    let path = root.join("lock.guard");
    if !path.exists() {
        std::fs::write(&path, b"").unwrap();
    }
    let file = File::open(&path).unwrap();
    file.lock().unwrap();
    file
}

fn tmp_entries(root: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(root.join("tmp"))
        .map(|dir| {
            dir.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_busy_guard_is_waited_for_no_longer_than_the_lock_timeout() {
    let root = temp_root("budget");
    let _busy = hold_guard(&root);
    // The ceilings sit below the 10 s guard wait the timeout must cap, with
    // room for durable writes: on a sparse disk image on a slow macOS runner
    // the claim's flushes alone have taken two seconds.
    for (limit, ceiling) in [(1.0, 8.0), (0.0, 7.0)] {
        let mut lock = StoreLock::new(&root).unwrap();
        let started = Instant::now();
        let error = lock
            .acquire_waiting("me", Some(Duration::from_secs_f64(limit)))
            .expect_err("the guard is held");
        let took = started.elapsed().as_secs_f64();
        assert_eq!(error.code, "lock/timeout", "{error:?}");
        assert!(
            took < ceiling,
            "--lock-timeout {limit} took {took:.1}s (the guard wait is capped by it)"
        );
        // The sentence says what is going on: a process changing the lock,
        // not a lock file nobody can read.
        assert!(
            error
                .message
                .contains("another process is changing the store lock"),
            "{}",
            error.message
        );
        assert!(
            !error.message.contains("cannot be read"),
            "{}",
            error.message
        );
    }
}

#[test]
fn a_claim_that_cannot_take_the_guard_leaves_no_staging_file() {
    let root = temp_root("staging");
    let _busy = hold_guard(&root);
    let mut lock = StoreLock::new(&root).unwrap();
    let _ = lock.acquire_waiting("me", Some(Duration::from_millis(300)));
    assert_eq!(tmp_entries(&root), Vec::<String>::new());
    assert!(!root.join("lock.json").exists());
}

#[test]
fn a_release_that_cannot_take_the_guard_keeps_the_verbs_result_and_warns() {
    let root = temp_root("release");
    let mut keep: Option<File> = None;
    // Timed from the end of the work, so the acquire's durable writes (slow
    // on a sparse disk image) are not counted against the release's short
    // guard wait.
    let mut released_from: Option<Instant> = None;
    let result = with_lock(&root, "work", |_| {
        // Someone else is in the middle of changing the lock when this work
        // finishes and the release runs.
        keep = Some(hold_guard(&root));
        released_from = Some(Instant::now());
        Ok(42)
    });
    assert_eq!(result.expect("the work succeeded; so does the verb"), 42);
    // Below the 10 s guard wait, with room for the deferral's durable writes
    // on a slow runner (see the ceilings above).
    assert!(
        released_from.unwrap().elapsed() < Duration::from_secs(9),
        "a release gives up on the guard after a moment, not ten seconds (took {:?})",
        released_from.unwrap().elapsed()
    );
    let warnings = take_late_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("will be reclaimed as stale"),
        "{}",
        warnings[0]
    );
    assert!(take_late_warnings().is_empty(), "drained");
    // The lock file is left whole: our complete stamp, which a later claimant
    // judges like any other (the pid dies with the process).
    let text = std::fs::read_to_string(root.join("lock.json")).unwrap();
    assert!(
        text.contains(&format!("\"pid\":{}", std::process::id())),
        "{text}"
    );
    drop(keep);
}

#[test]
fn a_symlink_or_directory_at_the_guard_is_named_and_comes_with_a_way_out() {
    for kind in ["symlink", "directory"] {
        let root = temp_root(kind);
        let guard = root.join("lock.guard");
        if kind == "symlink" {
            std::os::unix::fs::symlink("/etc/hostname", &guard).unwrap();
        } else {
            std::fs::create_dir(&guard).unwrap();
        }
        let mut lock = StoreLock::new(&root).unwrap();
        let error = lock.acquire("me").expect_err("the guard is unusable");
        assert_eq!(error.code, "lock/guard-unusable", "{kind}: {error:?}");
        let recover = error
            .detail
            .get("recover")
            .and_then(checkpoint_format::JsonValue::as_str)
            .unwrap_or_default();
        assert!(
            recover.contains("remove lock.guard") && recover.contains("no ckpt process"),
            "{kind}: {recover}"
        );
        assert!(!root.join("lock.json").exists(), "{kind}");
    }
}
