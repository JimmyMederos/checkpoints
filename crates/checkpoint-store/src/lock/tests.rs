#![cfg(test)]

use super::*;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-lock-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempRoot(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn stamp_bytes_are_canonical_fixed_point_with_pinned_fields() {
    let stamp = LockStamp {
        pid: 4242,
        host: "some-host".into(),
        command: "open-store".into(),
        started_at: "2026-08-17T20:53:20.000Z".into(),
    };
    let bytes = stamp.canonical_bytes().unwrap();
    let parsed = parse_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
    // Canonical rendering is a fixed point.
    assert_eq!(canonical_bytes(&parsed).unwrap(), bytes);
    let object = parsed.as_object().unwrap();
    assert_eq!(object.get("pid"), Some(&JsonValue::Int(4242)));
    assert_eq!(object.get("host"), Some(&JsonValue::from("some-host")));
    assert_eq!(object.get("command"), Some(&JsonValue::from("open-store")));
    assert_eq!(
        object.get("started_at"),
        Some(&JsonValue::from("2026-08-17T20:53:20.000Z"))
    );
}

#[test]
fn acquire_release_round_trip_and_double_acquire_is_held() {
    let root = TempRoot::new("roundtrip");
    let mut lock = StoreLock::new(root.path()).unwrap();
    lock.acquire("probe").unwrap();

    // The stamp on disk names this process, host, and command.
    let bytes = std::fs::read(root.path().join(LOCK_FILE)).unwrap();
    let owner = parse_stamp(&bytes);
    assert!(!owner.unreadable);
    assert_eq!(owner.pid, Some(i64::from(std::process::id())));
    assert!(owner.host.as_deref().is_some_and(|host| !host.is_empty()));
    assert!(owner.started_at.as_deref().unwrap().ends_with('Z'));

    // NO REENTRANCY (JS gate law): our own LIVE pid refuses.
    let err = StoreLock::new(root.path())
        .unwrap()
        .acquire("second")
        .unwrap_err();
    assert_eq!(err.code, "lock/held");
    assert_eq!(
        err.detail.get("reason"),
        Some(&JsonValue::from("process-alive"))
    );

    assert!(lock.release().unwrap());
    assert!(!root.path().join(LOCK_FILE).exists());
    // Second release: nothing held, nothing done.
    assert!(!lock.release().unwrap());
}

#[test]
fn foreign_host_is_refused_regardless_of_pid_liveness() {
    let root = TempRoot::new("foreign");
    for pid in [i64::from(std::process::id()), 0x7FFF_FFF0] {
        let stamp = LockStamp {
            pid,
            host: "other-host".into(),
            command: "theirs".into(),
            started_at: "2020-01-01T00:00:00.000Z".into(),
        };
        std::fs::write(
            root.path().join(LOCK_FILE),
            stamp.canonical_bytes().unwrap(),
        )
        .unwrap();
        let err = StoreLock::new(root.path())
            .unwrap()
            .with_host("definitely-not-other-host")
            .acquire("intruder")
            .unwrap_err();
        assert_eq!(err.code, "lock/held");
        assert_eq!(
            err.detail.get("reason"),
            Some(&JsonValue::from("foreign-host"))
        );
        // Refusal never removes the foreign lock.
        assert!(root.path().join(LOCK_FILE).exists());
    }
}

#[test]
fn dead_local_pid_reclaims_loudly_but_live_pid_never() {
    let root = TempRoot::new("reclaim");

    // LIVE holder (this very process) must never be reclaimed.
    let stamp = LockStamp {
        pid: i64::from(std::process::id()),
        host: host_name().unwrap(),
        command: "holder".into(),
        started_at: "2020-01-01T00:00:00.000Z".into(),
    };
    std::fs::write(
        root.path().join(LOCK_FILE),
        stamp.canonical_bytes().unwrap(),
    )
    .unwrap();
    let err = StoreLock::new(root.path())
        .unwrap()
        .acquire("x")
        .unwrap_err();
    assert_eq!(err.code, "lock/held");
    assert_eq!(
        err.detail.get("reason"),
        Some(&JsonValue::from("process-alive"))
    );

    // DEAD local pid reclaims with the loud notice.
    let stamp = LockStamp {
        pid: 0x7FFF_FFF0, // nothing real carries this pid
        host: host_name().unwrap(),
        command: "dead".into(),
        started_at: "2020-01-01T00:00:00.000Z".into(),
    };
    std::fs::write(
        root.path().join(LOCK_FILE),
        stamp.canonical_bytes().unwrap(),
    )
    .unwrap();
    let mut reclaimer = StoreLock::new(root.path()).unwrap();
    reclaimer.acquire("after-death").unwrap();
    let notice = reclaimer
        .notices()
        .iter()
        .find(|notice| notice.kind == "stale-lock-reclaimed")
        .expect("reclaim must be loud");
    assert_eq!(
        notice
            .detail
            .get("owner")
            .and_then(|owner| owner.as_object()),
        Some(&JsonObject::from([
            ("pid", JsonValue::Int(0x7FFF_FFF0)),
            ("host", JsonValue::from(host_name().unwrap())),
            ("started_at", JsonValue::from("2020-01-01T00:00:00.000Z")),
        ]))
    );
    assert!(reclaimer.release().unwrap());
}

#[test]
fn unreadable_lock_fresh_refused_then_reclaimed_after_grace() {
    let root = TempRoot::new("unreadable");
    std::fs::write(root.path().join(LOCK_FILE), b"").unwrap(); // mid-stamp kill shape

    // Fresh (default grace): refused, retry_after carried.
    let err = StoreLock::new(root.path())
        .unwrap()
        .acquire("too-soon")
        .unwrap_err();
    assert_eq!(err.code, "lock/held");
    assert_eq!(
        err.detail.get("reason"),
        Some(&JsonValue::from("unreadable-lock-fresh"))
    );
    assert_eq!(
        err.detail.get("retry_after_ms"),
        Some(&JsonValue::Int(UNREADABLE_LOCK_GRACE_MS as i64))
    );
    assert!(root.path().join(LOCK_FILE).exists());

    // Backdate beyond the grace window: reclaimable, loudly.
    backdate_mtime(&root.path().join(LOCK_FILE));
    let mut late = StoreLock::new(root.path()).unwrap();
    late.acquire("after-grace").unwrap();
    assert!(late
        .notices()
        .iter()
        .any(|notice| notice.kind == "unreadable-lock-reclaimed"));
    assert!(late.release().unwrap());

    // Zero-grace injection reclaims immediately (injectable window).
    std::fs::write(root.path().join(LOCK_FILE), b"garbage{{{").unwrap();
    let mut instant = StoreLock::new(root.path())
        .unwrap()
        .with_unreadable_grace_ms(0);
    instant.acquire("instant").unwrap();
    assert!(instant.release().unwrap());
}

fn backdate_mtime(path: &Path) {
    use std::fs::FileTimes;
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(old)).unwrap();
}

#[test]
fn release_never_deletes_a_foreign_stamp() {
    let root = TempRoot::new("ownership");
    let mut lock = StoreLock::new(root.path()).unwrap();
    lock.acquire("mine").unwrap();

    // The reclaim path (or an operator) rewrote the lock for ANOTHER owner.
    let theirs = LockStamp {
        pid: i64::from(std::process::id()), // even a matching pid…
        host: lock.host().to_string(),      // …and host…
        command: "theirs".into(),
        started_at: "1999-12-31T23:59:59.999Z".into(), // …different started_at
    };
    let their_bytes = theirs.canonical_bytes().unwrap();
    std::fs::write(root.path().join(LOCK_FILE), &their_bytes).unwrap();

    assert!(!lock.release().unwrap(), "release must not steal");
    assert_eq!(
        std::fs::read(root.path().join(LOCK_FILE)).unwrap(),
        their_bytes,
        "another owner's lock survived our release"
    );
    assert!(lock
        .notices()
        .iter()
        .any(|notice| notice.kind == "lock-not-ours-at-release"));
}

#[test]
fn authority_release_never_deletes_a_same_stamp_replacement_inode() {
    let root = TempRoot::new("authority-release-race");
    std::fs::create_dir_all(root.path().join("tmp")).unwrap();
    let authority = checkpoint_fs::PlatformRootedDir::open(root.path()).unwrap();
    let mut lock = StoreLock::new_on_authority(root.path(), &authority).unwrap();
    lock.acquire("mine").unwrap();
    let bytes = std::fs::read(root.path().join(LOCK_FILE)).unwrap();
    std::fs::remove_file(root.path().join(LOCK_FILE)).unwrap();
    std::fs::write(root.path().join(LOCK_FILE), &bytes).unwrap();
    let error = lock.release().unwrap_err();
    assert_eq!(error.code, "fs/file-identity-changed");
    assert_eq!(std::fs::read(root.path().join(LOCK_FILE)).unwrap(), bytes);
}

#[test]
fn authority_release_retains_zero_byte_transition_evidence() {
    let root = TempRoot::new("authority-release-clean");
    std::fs::create_dir_all(root.path().join("tmp")).unwrap();
    let authority = checkpoint_fs::PlatformRootedDir::open(root.path()).unwrap();
    let mut lock = StoreLock::new_on_authority(root.path(), &authority).unwrap();
    lock.acquire("mine").unwrap();
    assert!(lock.release().unwrap());
    assert!(!root.path().join(LOCK_FILE).exists());
    let transitions: Vec<_> = std::fs::read_dir(root.path().join("tmp"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    assert_eq!(transitions.len(), 1);
    assert!(transitions[0]
        .file_name()
        .to_string_lossy()
        .starts_with("lock-release-"));
    assert_eq!(transitions[0].metadata().unwrap().len(), 0);
}

#[test]
fn with_lock_wraps_work_and_releases_through_inner_refusals() {
    let root = TempRoot::new("withlock");
    let outcome: Result<i32, CheckpointError> = with_lock(root.path(), "probe", |_| {
        Err(refusal("boom/nope", "inner", JsonObject::new()))
    });
    assert_eq!(outcome.unwrap_err().code, "boom/nope");
    // The lock was still released.
    assert!(!root.path().join(LOCK_FILE).exists());

    let value = with_lock(root.path(), "probe", |_| Ok(7)).unwrap();
    assert_eq!(value, 7);
    assert!(!root.path().join(LOCK_FILE).exists());
}

#[test]
fn only_a_c_locale_lstart_is_trusted_as_a_start_time() {
    // What `LC_ALL=C ps -o lstart=` prints (second resolution).
    assert!(valid_lstart("Tue Oct 21 04:30:42 2026"));
    assert!(valid_lstart("Tue Oct  1 04:30:42 2026"));
    // Localised, reordered or truncated output is an unknown start time,
    // which the caller treats as alive: never a mismatch.
    for bad in [
        "",
        "mar. oct. 21 04:30:42 2026 extra",
        "Dienstag 21 Oktober 2026 04:30",
        "21 Oct 2026 04:30:42",
        "Tue Oct 21 4:30:42 2026",
        "Tue Oct 21 04:30:42 26",
    ] {
        assert!(!valid_lstart(bad), "{bad:?}");
    }
}
