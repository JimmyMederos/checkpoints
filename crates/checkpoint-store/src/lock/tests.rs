#![cfg(test)]

use super::owner::stamp_payload;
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
        let _ = checkpoint_testdir::remove_tree(&self.0);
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

    // NO REENTRANCY: our own LIVE pid refuses.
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
fn dropping_a_held_lock_releases_it_during_unwind() {
    let root = TempRoot::new("drop-release");
    let unwind = std::panic::catch_unwind(|| {
        let mut lock = StoreLock::new(root.path()).unwrap();
        lock.acquire("holder").unwrap();
        assert!(lock.file().exists());
        std::panic::panic_any("simulated panic while holding the lock");
    });
    assert_eq!(
        unwind.unwrap_err().downcast_ref::<&str>(),
        Some(&"simulated panic while holding the lock")
    );
    assert!(!root.path().join(LOCK_FILE).exists());
    let mut next = StoreLock::new(root.path()).unwrap();
    next.acquire("next").unwrap();
    drop(next);
    assert!(!root.path().join(LOCK_FILE).exists());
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
    std::fs::write(root.path().join(LOCK_FILE), stamp_payload(&stamp).unwrap()).unwrap();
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

/// A grace no test outlasts, for a lock that is to be found fresh. With the
/// default of 10 s a slow runner stalled past it between the write and the
/// look, and the lock was rightly reclaimed.
const LONG_GRACE_MS: u64 = 3_600_000;

#[test]
fn unreadable_lock_fresh_refused_then_reclaimed_after_grace() {
    let root = TempRoot::new("unreadable");
    std::fs::write(root.path().join(LOCK_FILE), b"").unwrap(); // mid-stamp kill shape

    // Fresh: refused, retry_after carried. The grace is the default one
    // unless a test says otherwise.
    let lock = StoreLock::new(root.path()).unwrap();
    assert_eq!(
        lock.unreadable_grace,
        Duration::from_millis(UNREADABLE_LOCK_GRACE_MS)
    );
    let err = lock
        .with_unreadable_grace_ms(LONG_GRACE_MS)
        .acquire("too-soon")
        .unwrap_err();
    assert_eq!(err.code, "lock/held");
    assert_eq!(
        err.detail.get("reason"),
        Some(&JsonValue::from("unreadable-lock-fresh"))
    );
    assert_eq!(
        err.detail.get("retry_after_ms"),
        Some(&JsonValue::Int(LONG_GRACE_MS as i64))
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

/// A stamp that parses but names no pid is unreadable: it is held through
/// the grace window like an empty stamp, not reclaimed at once as if its
/// owner were provably dead (#77).
#[test]
fn a_local_stamp_without_a_pid_is_unreadable_and_waits_out_the_grace() {
    let root = TempRoot::new("no-pid");
    let stamp = br#"{"host":"this-host","started_at":"2026-01-01T00:00:00.000Z","command":"save"}"#;
    std::fs::write(root.path().join(LOCK_FILE), stamp).unwrap();
    let err = StoreLock::new(root.path())
        .unwrap()
        .with_host("this-host")
        .with_unreadable_grace_ms(LONG_GRACE_MS)
        .acquire("too-soon")
        .unwrap_err();
    assert_eq!(err.code, "lock/held");
    assert_eq!(
        err.detail.get("reason"),
        Some(&JsonValue::from("unreadable-lock-fresh"))
    );
    assert!(root.path().join(LOCK_FILE).exists());

    backdate_mtime(&root.path().join(LOCK_FILE));
    let mut late = StoreLock::new(root.path()).unwrap().with_host("this-host");
    late.acquire("after-grace").unwrap();
    assert!(late
        .notices()
        .iter()
        .any(|notice| notice.kind == "unreadable-lock-reclaimed"));
    assert!(late.release().unwrap());
}

#[test]
fn a_foreign_machine_with_no_pid_is_held_after_the_grace() {
    let root = TempRoot::new("no-pid-foreign-machine");
    let mut lock = StoreLock::new(root.path())
        .unwrap()
        .with_host("this-host")
        .with_unreadable_grace_ms(0);
    let bytes = br#"{"host":"this-host","machine_id":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}"#;
    std::fs::write(lock.file(), bytes).unwrap();
    let error = lock.acquire("contender").unwrap_err();
    assert_eq!(error.code, "lock/held");
    assert_eq!(
        error.detail.get("reason"),
        Some(&JsonValue::from("foreign-host"))
    );
    assert_eq!(std::fs::read(lock.file()).unwrap(), bytes);
}

#[test]
fn a_foreign_or_hostless_stamp_without_a_pid_stays_a_foreign_holder() {
    for (name, stamp) in [
        (
            "no-pid-foreign",
            &br#"{"host":"elsewhere","command":"save"}"#[..],
        ),
        ("no-pid-hostless", &br#"{"command":"save"}"#[..]),
    ] {
        let root = TempRoot::new(name);
        std::fs::write(root.path().join(LOCK_FILE), stamp).unwrap();
        backdate_mtime(&root.path().join(LOCK_FILE));
        let err = StoreLock::new(root.path())
            .unwrap()
            .with_host("this-host")
            .acquire("aged")
            .unwrap_err();
        assert_eq!(err.code, "lock/held", "{name}");
        assert_eq!(
            err.detail.get("reason"),
            Some(&JsonValue::from("foreign-host")),
            "{name}"
        );
        assert!(root.path().join(LOCK_FILE).exists(), "{name}");
    }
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
    assert!(
        !lock.release().unwrap(),
        "release must not delete a replacement inode"
    );
    assert!(lock
        .notices()
        .iter()
        .any(|notice| notice.kind == "lock-not-ours-at-release"));
    assert_eq!(std::fs::read(root.path().join(LOCK_FILE)).unwrap(), bytes);
}

#[test]
fn authority_release_unlinks_the_transition() {
    let root = TempRoot::new("authority-release-clean");
    std::fs::create_dir_all(root.path().join("tmp")).unwrap();
    let authority = checkpoint_fs::PlatformRootedDir::open(root.path()).unwrap();
    let mut lock = StoreLock::new_on_authority(root.path(), &authority).unwrap();
    lock.acquire("mine").unwrap();
    assert!(lock.release().unwrap());
    assert!(!root.path().join(LOCK_FILE).exists());
    assert!(std::fs::read_dir(root.path().join("tmp"))
        .unwrap()
        .next()
        .is_none());
}

#[test]
fn authority_lock_reclaims_empty_lock_after_grace_and_leaves_tmp_clean() {
    let root = TempRoot::new("authority-empty-lock");
    std::fs::create_dir_all(root.path().join("tmp")).unwrap();
    std::fs::write(root.path().join(LOCK_FILE), b"").unwrap();
    let authority = PlatformRootedDir::open(root.path()).unwrap();

    // Fresh empty lock: refused, nothing left in tmp/.
    let mut fresh = StoreLock::new_on_authority(root.path(), &authority)
        .unwrap()
        .with_unreadable_grace_ms(LONG_GRACE_MS);
    let err = fresh.acquire("gc").unwrap_err();
    assert_eq!(err.code, "lock/held");
    assert_eq!(
        err.detail.get("reason"),
        Some(&JsonValue::from("unreadable-lock-fresh"))
    );
    assert!(std::fs::read_dir(root.path().join("tmp"))
        .unwrap()
        .next()
        .is_none());

    // Past the grace window: reclaimed loudly through the authority.
    backdate_mtime(&root.path().join(LOCK_FILE));
    let mut stale = StoreLock::new_on_authority(root.path(), &authority).unwrap();
    stale.acquire("gc").unwrap();
    assert!(stale
        .notices()
        .iter()
        .any(|notice| notice.kind == "unreadable-lock-reclaimed"));
    let owner = parse_stamp(&std::fs::read(root.path().join(LOCK_FILE)).unwrap());
    assert!(!owner.unreadable);
    assert_eq!(owner.pid, Some(i64::from(std::process::id())));
    assert!(stale.release().unwrap());
    assert!(!root.path().join(LOCK_FILE).exists());
    assert!(std::fs::read_dir(root.path().join("tmp"))
        .unwrap()
        .next()
        .is_none());

    #[cfg(unix)]
    {
        // A symlink at lock.json is never witnessable and never reclaimed.
        let target = root.path().join("symlink-target");
        std::fs::write(&target, b"").unwrap();
        backdate_mtime(&target);
        std::os::unix::fs::symlink(&target, root.path().join(LOCK_FILE)).unwrap();
        let mut linked = StoreLock::new_on_authority(root.path(), &authority)
            .unwrap()
            .with_unreadable_grace_ms(0);
        let err = linked.acquire("gc").unwrap_err();
        assert_eq!(err.code, "lock/held");
        assert!(root
            .path()
            .join(LOCK_FILE)
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
    }
}

#[test]
fn authority_reclaim_identity_change_retries_instead_of_aborting_wait() {
    let root = TempRoot::new("authority-reclaim-race");
    std::fs::create_dir_all(root.path().join("tmp")).unwrap();
    let authority = PlatformRootedDir::open(root.path()).unwrap();

    // Plant a dead local-pid lock and observe it with an authority lock.
    let dead = LockStamp {
        pid: 0x7FFF_FFF0,
        host: host_name().unwrap(),
        command: "dead".into(),
        started_at: "2020-01-01T00:00:00.000Z".into(),
    };
    std::fs::write(root.path().join(LOCK_FILE), dead.canonical_bytes().unwrap()).unwrap();
    let mut waiter = StoreLock::new_on_authority(root.path(), &authority).unwrap();
    let (owner, judged) = waiter.observe_owner().unwrap();
    assert!(owner.is_some() && judged.is_some());

    // Another contender wins the reclaim and installs a fresh inode.
    std::fs::remove_file(root.path().join(LOCK_FILE)).unwrap();
    let mut winner = StoreLock::new(root.path()).unwrap();
    winner.acquire("winner").unwrap();
    let winner_bytes = std::fs::read(root.path().join(LOCK_FILE)).unwrap();

    // Losing the reclaim race returns Ok(false) (retry), never aborts with
    // fs/file-identity-changed, and leaves the winner's lock untouched.
    assert!(!waiter.reclaim_judged(judged).unwrap());
    assert_eq!(
        std::fs::read(root.path().join(LOCK_FILE)).unwrap(),
        winner_bytes
    );

    // Waiting acquire waits out the live winner and acquires cleanly. The
    // limit only bounds a hang: the winner's release holds the guard through
    // its durable writes, which took over 5 s on the macOS Intel runner's
    // sparse disk image (a `lock/timeout` with reason `guard-busy`).
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        winner.release().unwrap();
    });
    waiter
        .acquire_waiting("gc", Some(Duration::from_secs(30)))
        .unwrap();
    releaser.join().unwrap();
    assert!(waiter.release().unwrap());
    assert!(!root.path().join(LOCK_FILE).exists());
    assert!(std::fs::read_dir(root.path().join("tmp"))
        .unwrap()
        .next()
        .is_none());
}

#[cfg(unix)]
#[test]
fn authority_release_defers_when_guard_is_held() {
    let root = TempRoot::new("authority-release-defer");
    std::fs::create_dir_all(root.path().join("tmp")).unwrap();
    let authority = PlatformRootedDir::open(root.path()).unwrap();
    let _ = take_late_warnings();

    let mut held_guard: Option<std::fs::File> = None;
    let started = std::cell::Cell::new(None);
    let result = with_lock_on_authority(root.path(), &authority, "gc", |_| {
        let guard_path = root.path().join(GUARD_FILE);
        let guard_file = std::fs::File::open(&guard_path).unwrap();
        guard_file.lock().unwrap();
        held_guard = Some(guard_file);
        started.set(Some(Instant::now()));
        Ok(99)
    });
    assert_eq!(result.expect("finished GC must not turn into an error"), 99);
    assert!(
        started.get().unwrap().elapsed() < Duration::from_secs(9),
        "GC release uses the short guard wait, not the 10 s acquire wait"
    );
    let warnings = take_late_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("will be reclaimed as stale"),
        "{}",
        warnings[0]
    );
    let text = std::fs::read_to_string(root.path().join(LOCK_FILE)).unwrap();
    assert!(text.contains(&format!("\"pid\":{}", std::process::id())));
    drop(held_guard);
}

#[test]
fn reclaiming_a_hard_linked_lock_preserves_project_bytes() {
    for mode in ["plain", "history", "gc"] {
        let root = TempRoot::new(mode);
        let store = root.path().join("store");
        std::fs::create_dir_all(store.join("tmp")).unwrap();
        let authority = PlatformRootedDir::open(&store).unwrap();
        let mut lock = if mode == "gc" {
            StoreLock::new_on_authority(&store, &authority).unwrap()
        } else {
            StoreLock::new(&store).unwrap()
        };
        if mode == "history" {
            lock.authority = Some(authority);
        }
        let stamp = stamp_payload(&LockStamp {
            pid: 0x7fff_fff0,
            host: lock.host().to_owned(),
            command: "dead".into(),
            started_at: "2020-01-01T00:00:00.000Z".into(),
        })
        .unwrap();
        let project_file = root.path().join("project-file");
        std::fs::write(&project_file, &stamp).unwrap();
        std::fs::hard_link(&project_file, store.join(LOCK_FILE)).unwrap();
        lock.acquire("reclaimer").unwrap();
        assert!(lock
            .notices()
            .iter()
            .any(|n| n.kind == "stale-lock-reclaimed"));
        assert_ne!(std::fs::read(store.join(LOCK_FILE)).unwrap(), stamp);
        assert_eq!(std::fs::read(&project_file).unwrap(), stamp, "{mode}");
        assert!(lock.release().unwrap());
        assert_eq!(std::fs::read(&project_file).unwrap(), stamp, "{mode}");
    }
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

// ---------------------------------------------------------------------------
// "Dead" needs positive proof: the judgement is made against a fake /proc root
// (the root is injected, never a verdict).
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod procfs {
    use super::*;

    const NS: &str = "pid:[4026531836]";
    const BOOT: &str = "a1234567-1234-4000-8000-000000000001";
    const OTHER_BOOT: &str = "b1234567-1234-4000-8000-000000000001";

    struct Built {
        proc: Procfs,
        _dir: TempRoot,
    }

    /// What a fake /proc shows.
    struct Fake {
        sees_itself: bool,
        hidepid: Option<&'static str>, // None: no mountinfo line at all
        namespace: Option<&'static str>,
        boot_id: Option<&'static str>,
        /// (pid, start time) of live processes.
        live: Vec<(i64, &'static str)>,
    }

    impl Fake {
        /// A /proc as a normal host shows it: visible, nothing hidden, the
        /// initial namespace.
        fn host() -> Fake {
            Fake {
                sees_itself: true,
                hidepid: Some("0"),
                namespace: Some(NS),
                boot_id: Some(BOOT),
                live: vec![(500, "7000")],
            }
        }

        fn build(&self, tag: &str) -> Built {
            let t = TempRoot::new(tag);
            let root = t.path().to_path_buf();

            if self.sees_itself {
                write(
                    &root,
                    "self/stat",
                    "100 (ckpt) S 1 100 100 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0\n",
                );
                if let Some(hidepid) = self.hidepid {
                    write(
                        &root,
                        "self/mountinfo",
                        &format!("36 35 0:31 / /proc rw,nosuid shared:5 - proc proc rw,hidepid={hidepid}\n"),
                    );
                }
                if let Some(ns) = self.namespace {
                    std::fs::create_dir_all(root.join("self/ns")).unwrap();
                    std::os::unix::fs::symlink(ns, root.join("self/ns/pid")).unwrap();
                }
            }
            if let Some(boot) = self.boot_id {
                write(&root, "sys/kernel/random/boot_id", &format!("{boot}\n"));
            }
            for (pid, start) in &self.live {
                // Field 22 is the 20th after the ')'.
                write(
                    &root,
                    &format!("{pid}/stat"),
                    &format!("{pid} (a b) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0\n"),
                );
            }
            Built {
                proc: Procfs { root },
                _dir: t,
            }
        }
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn owner(pid: i64, ns: Option<&str>, start: Option<&str>, boot: Option<&str>) -> OwnerStamp {
        OwnerStamp {
            pid: Some(pid),
            host: Some("h".into()),
            started_at: None,
            pid_start: start.map(str::to_string),
            pid_ns: ns.map(str::to_string),
            boot_id: boot.map(str::to_string),
            machine_id: super::super::owner::MachineStamp::Legacy,
            unreadable: false,
        }
    }

    #[test]
    fn a_missing_pid_is_dead_only_when_proc_is_visible_unhidden_and_the_namespace_is_ours() {
        let dead = owner(999, Some(NS), None, Some(BOOT));
        // The baseline: everything lines up, so the missing entry proves it.
        assert!(owner_provably_dead_in(
            &Fake::host().build("a").proc,
            &dead,
            None
        ));

        // No /proc of our own (a chroot or sandbox): every pid looks absent.
        let mut f = Fake::host();
        f.sees_itself = false;
        assert!(!owner_provably_dead_in(&f.build("b").proc, &dead, None));

        // hidepid hides other users' live processes; it, or an unreadable
        // mount table, leaves "absent" unproven.
        for hidepid in ["1", "2", "invisible"] {
            let mut f = Fake::host();
            f.hidepid = Some(hidepid);
            assert!(
                !owner_provably_dead_in(&f.build("c").proc, &dead, None),
                "hidepid={hidepid}"
            );
        }
        let mut f = Fake::host();
        f.hidepid = None;
        assert!(
            !owner_provably_dead_in(&f.build("d").proc, &dead, None),
            "no mount line"
        );

        // Our own namespace unknown, or the stamp's different.
        let mut f = Fake::host();
        f.namespace = None;
        assert!(!owner_provably_dead_in(&f.build("e").proc, &dead, None));
        let elsewhere = owner(999, Some("pid:[4026539999]"), None, Some(BOOT));
        assert!(!owner_provably_dead_in(
            &Fake::host().build("f").proc,
            &elsewhere,
            None
        ));
    }

    #[test]
    fn a_stamp_without_a_namespace_cannot_be_probed() {
        let owner = owner(999, None, None, Some(BOOT));
        assert!(!owner_provably_dead_in(
            &Fake::host().build("no-namespace").proc,
            &owner,
            None
        ));
    }

    #[test]
    fn a_live_pid_is_the_holder_unless_its_start_time_differs() {
        let same = owner(500, Some(NS), Some("7000"), Some(BOOT));
        let reused = owner(500, Some(NS), Some("1"), Some(BOOT));
        let unrecorded = owner(500, Some(NS), None, Some(BOOT));
        let built = Fake::host().build("j");
        let proc = &built.proc;
        assert!(!owner_provably_dead_in(proc, &same, None));
        assert!(owner_provably_dead_in(proc, &reused, None));
        assert!(!owner_provably_dead_in(proc, &unrecorded, None));
    }

    #[test]
    fn procfs_boot_id_matches_a_normalized_stamp() {
        let mut fake = Fake::host();
        fake.boot_id = Some("A1234567-1234-4000-8000-000000000001");
        let built = fake.build("uppercase-boot");
        let dead = owner(999, Some(NS), None, Some(BOOT));
        assert!(owner_provably_dead_in(&built.proc, &dead, None));
    }

    #[test]
    fn machine_id_must_match_when_the_stamp_contains_one() {
        let built = Fake::host().build("machine");
        let digest = "a".repeat(64);
        let payload = |machine_field: &str| {
            format!(
                r#"{{"pid":999,"host":"h","pid_ns":"{NS}","boot_id":"{BOOT}",{machine_field}}}"#
            )
        };
        let owner = parse_stamp(payload(&format!(r#""machine_id":"{digest}""#)).as_bytes());
        assert!(owner_provably_dead_in(&built.proc, &owner, Some(&digest)));
        assert!(!owner_provably_dead_in(&built.proc, &owner, None));
        for value in ["null", "7", r#""""#] {
            let malformed = parse_stamp(payload(&format!(r#""machine_id":{value}"#)).as_bytes());
            assert!(matches!(
                malformed.machine_id,
                super::super::owner::MachineStamp::Invalid
            ));
            assert!(!owner_provably_dead_in(
                &built.proc,
                &malformed,
                Some(&digest)
            ));
        }
    }

    #[test]
    fn a_pid_can_only_be_judged_in_the_boot_that_stamped_it() {
        let built = Fake::host().build("boot");
        for boot in [None, Some(OTHER_BOOT)] {
            let other = owner(999, Some(NS), None, boot);
            assert!(!owner_provably_dead_in(&built.proc, &other, None));
        }
        let same = owner(999, Some(NS), None, Some(BOOT));
        assert!(owner_provably_dead_in(&built.proc, &same, None));
        let mut f = Fake::host();
        f.boot_id = None;
        assert!(!owner_provably_dead_in(
            &f.build("no-boot").proc,
            &same,
            None
        ));
    }
}
