//! Lock probes — real subprocesses + real fs over disposable roots
//! (two openers, two writers, a lock holder that dies, reclaim, ownership).
//!
//! An in-process race proves nothing about a filesystem claim, so contention
//! runs between REAL processes: this test binary respawns itself in helper
//! modes (`lock_helper_entrypoint` below is the dispatch point; the parent
//! selects the mode through env vars).

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use checkpoint_store::{init_store, StoreLock};

// ---------------------------------------------------------------------------
// Helper-subprocess plumbing
// ---------------------------------------------------------------------------

const ENV_MODE: &str = "CKPT_RS_LOCK_HELPER";
const ENV_ROOT: &str = "CKPT_RS_LOCK_ROOT";
const ENV_COMMAND: &str = "CKPT_RS_LOCK_COMMAND";
const ENV_HOLD_MS: &str = "CKPT_RS_LOCK_HOLD_MS";
/// When set, a `hold` helper or a `try-once` winner holds the lock until its
/// stdin closes instead of for `ENV_HOLD_MS`: the parent closes it only after
/// it has read the other side's outcome, so that attempt always overlaps the
/// hold however slowly the second process starts.
const ENV_HOLD_UNTIL_EOF: &str = "CKPT_RS_LOCK_HOLD_UNTIL_EOF";

/// Dispatch point for respawned helpers. With no mode env set (an ordinary
/// `cargo test` run) it returns immediately.
#[test]
fn lock_helper_entrypoint() {
    let Ok(mode) = std::env::var(ENV_MODE) else {
        return;
    };
    let root = PathBuf::from(std::env::var(ENV_ROOT).expect("helper root"));
    let command = std::env::var(ENV_COMMAND).unwrap_or_else(|_| "probe".into());
    let hold_ms: u64 = std::env::var(ENV_HOLD_MS)
        .ok()
        .and_then(|ms| ms.parse().ok())
        .unwrap_or(500);
    match mode.as_str() {
        // Acquire, announce, hold the lock, release cleanly.
        "hold" => {
            let mut lock = StoreLock::new(&root).expect("helper constructs");
            lock.acquire(&command).expect("helper acquires");
            println!("READY pid={}", std::process::id());
            if std::env::var_os(ENV_HOLD_UNTIL_EOF).is_some() {
                let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            } else {
                std::thread::sleep(Duration::from_millis(hold_ms));
            }
            // Release honestly reported, never asserted: the ownership law
            // means a mid-hold rewrite makes release REFUSE, and this helper
            // must exit 0 either way.
            let released = lock.release().unwrap_or(false);
            println!("RELEASED released={released}");
        }
        // ONE acquire attempt; report the outcome as a single line. A WINNER
        // HOLDS briefly before releasing so a concurrently spawned loser
        // observes a LIVE holder rather than an already-dead pid.
        "try-once" => match StoreLock::new(&root) {
            Err(err) => println!("HOST-UNAVAILABLE {}", err.code),
            Ok(mut lock) => match lock.acquire(&command) {
                Ok(()) => {
                    println!("ACQUIRED pid={}", std::process::id());
                    if std::env::var_os(ENV_HOLD_UNTIL_EOF).is_some() {
                        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
                    } else {
                        std::thread::sleep(Duration::from_millis(hold_ms));
                    }
                    let _ = lock.release();
                }
                Err(err) => println!(
                    "HELD code={} reason={} owner_pid={}",
                    err.code,
                    detail_field(&err.detail, "reason"),
                    owner_pid_of(&root.join("lock.json"))
                ),
            },
        },
        "unwind-clock" => {
            use std::sync::atomic::AtomicBool;
            let clock_used = AtomicBool::new(false);
            let panic = std::panic::catch_unwind(|| {
                let mut lock = StoreLock::new(&root).unwrap().with_now_epoch_ms(move || {
                    assert!(
                        !clock_used.swap(true, Ordering::Relaxed),
                        "late clock panic"
                    );
                    1_700_000_000_000
                });
                lock.acquire("unwind").unwrap();
                // Release follows its not-ours path, which records a timestamp.
                let installed =
                    checkpoint_format::parse_json(&std::fs::read_to_string(lock.file()).unwrap())
                        .unwrap()
                        .into_object()
                        .unwrap();
                let mut replacement = installed;
                replacement.set("pid", checkpoint_format::JsonValue::Int(1));
                std::fs::write(
                    lock.file(),
                    checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(
                        replacement,
                    ))
                    .unwrap(),
                )
                .unwrap();
                std::panic::panic_any("original unwind");
            });
            assert_eq!(
                panic.unwrap_err().downcast_ref::<&str>(),
                Some(&"original unwind")
            );
            assert_eq!(owner_pid_of(&root.join("lock.json")), "1");
        }
        other => panic!("unknown helper mode {other}"),
    }
}

fn detail_field(detail: &checkpoint_format::JsonObject, key: &str) -> String {
    match detail.get(key) {
        Some(checkpoint_format::JsonValue::Str(text)) => text.clone(),
        _ => "none".into(),
    }
}

fn owner_pid_of(path: &Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| checkpoint_format::parse_json(&text).ok())
        .and_then(|parsed| {
            parsed.as_object().cloned().and_then(|object| {
                object.get("pid").map(|pid| match pid {
                    checkpoint_format::JsonValue::Int(pid) => pid.to_string(),
                    other => format!("{other:?}"),
                })
            })
        })
        .unwrap_or_else(|| "?".into())
}

/// A respawned helper whose stdout stays OPEN across reads: closing the
/// pipe early would SIGPIPE-kill the helper mid-summary (a broken probe is
/// not a finding).
struct Helper {
    child: Child,
    stdout: Option<std::process::ChildStdout>,
}

impl Helper {
    fn spawn(mode: &str, root: &Path, extra: &[(&str, String)]) -> Self {
        let exe = std::env::current_exe().expect("current test binary");
        let child = Command::new(exe)
            .args(["lock_helper_entrypoint", "--exact", "--nocapture"])
            .env(ENV_MODE, mode)
            .env(ENV_ROOT, root.display().to_string())
            .envs(extra.iter().map(|(key, value)| (*key, value.clone())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn helper");
        Helper {
            child,
            stdout: None, // filled lazily by next_line
        }
    }

    /// Next PROTOCOL line, skipping the libtest banner.
    fn next_line(&mut self) -> String {
        if self.stdout.is_none() {
            self.stdout = Some(self.child.stdout.take().expect("piped stdout"));
        }
        let mut reader = BufReader::new(self.stdout.as_mut().expect("stdout"));
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read helper line");
            if line.is_empty() {
                panic!("helper closed stdout before announcing");
            }
            let line = line.trim_end();
            if line.starts_with("READY ")
                || line.starts_with("ACQUIRED ")
                || line.starts_with("HELD ")
                || line.starts_with("RELEASED")
                || line.starts_with("HOST-UNAVAILABLE ")
            {
                return line.to_string();
            }
        }
    }

    fn kill(&mut self) {
        self.child.kill().expect("kill helper");
    }

    /// Drain remaining output to EOF (so the helper can never block or
    /// SIGPIPE on its summary), then reap it.
    fn wait(&mut self) -> bool {
        // Close stdin first: a winner holding until EOF exits only then.
        drop(self.child.stdin.take());
        if self.stdout.is_none() {
            self.stdout = Some(self.child.stdout.take().expect("piped stdout"));
        }
        {
            let mut reader = BufReader::new(self.stdout.as_mut().expect("stdout"));
            let mut rest = String::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => rest.push_str(&line),
                    Err(_) => break,
                }
            }
        }
        self.stdout = None;
        self.child.wait().expect("reap helper").success()
    }
}

// ---------------------------------------------------------------------------

fn temp_root(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-lockprobe-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn write_stamp(root: &Path, pid: i64, host: &str, started_at: &str, command: &str) {
    let text = format!(
        "{{\"command\":\"{command}\",\"host\":\"{host}\",\"pid\":{pid},\"started_at\":\"{started_at}\"}}"
    );
    std::fs::write(root.join("lock.json"), text).unwrap();
}

/// TWO REAL PROCESSES RACE FOR ONE LOCK: exactly one wins the link claim,
/// the loser refuses with lock/held / process-alive naming the WINNER's pid.
/// Laddered over rounds. The winner holds until both outcomes are read (its
/// stdin closes when it is reaped), so a racer that starts late on a slow
/// machine still meets a live holder instead of a lock already released.
#[test]
fn two_processes_race_exactly_one_wins() {
    for round in 0..5 {
        let root = temp_root(&format!("race-{round}"));
        let racer = |name: &str| {
            Helper::spawn(
                "try-once",
                &root,
                &[
                    (ENV_COMMAND, name.to_string()),
                    (ENV_HOLD_UNTIL_EOF, "1".to_string()),
                ],
            )
        };
        let mut a = racer("racer-a");
        let mut b = racer("racer-b");

        // Winner announces first (it prints right after acquiring); give the
        // loser its line too, then join both.
        let line_a = a.next_line();
        let line_b = b.next_line();
        assert!(a.wait(), "racer-a exited cleanly");
        assert!(b.wait(), "racer-b exited cleanly");

        let outcomes = [&line_a, &line_b];
        let acquired = outcomes
            .iter()
            .filter(|line| line.starts_with("ACQUIRED"))
            .count();
        let held_alive = outcomes
            .iter()
            .filter(|line| line.starts_with("HELD code=lock/held reason=process-alive"))
            .count();
        assert_eq!(
            acquired, 1,
            "round {round}: exactly one winner (a={line_a:?} b={line_b:?})"
        );
        assert_eq!(
            held_alive, 1,
            "round {round}: the loser was refused process-alive (a={line_a:?} b={line_b:?})"
        );

        // The loser's refusal names the WINNER's pid as the live owner.
        let winner_pid = [line_a.clone(), line_b.clone()]
            .iter()
            .find_map(|line| line.strip_prefix("ACQUIRED pid=").map(str::to_string))
            .expect("one winner line");
        let loser_line = if line_a.starts_with("HELD") {
            &line_a
        } else {
            &line_b
        };
        let owner_pid = loser_line
            .split("owner_pid=")
            .nth(1)
            .expect("owner_pid field")
            .to_string();
        assert_eq!(
            owner_pid, winner_pid,
            "round {round}: refusal names the live winner"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

/// THE LOCK-HOLDER-DIES PROBE (direction 1): a holder SIGKILLed BETWEEN its
/// link and its release leaves a VALID dead-local-pid stamp, and the next
/// opener reclaims it LOUDLY — the store comes back without hand-deleting
/// files.
#[test]
fn killed_holder_is_reclaimed_loudly() {
    let root = temp_root("holder-dies");
    let mut holder = Helper::spawn(
        "hold",
        &root,
        &[
            (ENV_COMMAND, "doomed".to_string()),
            (ENV_HOLD_MS, "60000".to_string()),
        ],
    );

    // Rendezvous: the holder HAS the lock (its claim fully landed).
    let ready = holder.next_line();
    let holder_pid: i64 = ready
        .strip_prefix("READY pid=")
        .expect("ready announcement")
        .parse()
        .expect("holder pid");

    // SIGKILL: no unwinding, no release, no cleanup.
    holder.kill();
    assert!(!holder.wait(), "the holder really died");

    // What died left behind is a VALID stamp for a DEAD LOCAL pid.
    let bytes = std::fs::read_to_string(root.join("lock.json")).expect("stamp survives");
    let parsed = checkpoint_format::parse_json(&bytes).expect("stamp parses");
    let object = parsed.as_object().expect("stamp object");
    assert_eq!(
        object.get("pid"),
        Some(&checkpoint_format::JsonValue::Int(holder_pid))
    );
    assert!(object.get("command").is_some());

    // Next opener: reclaims, loudly, and owns the store afterwards.
    let mut next = StoreLock::new(&root).expect("next opener constructs");
    next.acquire("after-death")
        .expect("dead holder is reclaimable");
    let notice = next
        .notices()
        .iter()
        .find(|notice| notice.kind == "stale-lock-reclaimed")
        .expect("the reclaim must be loud");
    let owner = notice
        .detail
        .get("owner")
        .and_then(checkpoint_format::JsonValue::as_object)
        .expect("notice carries the old owner");
    assert_eq!(
        owner.get("pid"),
        Some(&checkpoint_format::JsonValue::Int(holder_pid)),
        "the notice names WHO was displaced"
    );
    assert!(next.release().unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

/// THE LOCK-HOLDER-DIES PROBE (direction 2): a LIVE holder is never
/// reclaimable — the second writer refuses with process-alive and the
/// holder's stamp stays untouched.
#[test]
fn live_holder_is_never_reclaimed() {
    let root = temp_root("live-holder");
    let mut holder = Helper::spawn(
        "hold",
        &root,
        &[
            (ENV_COMMAND, "holder".to_string()),
            (ENV_HOLD_UNTIL_EOF, "1".to_string()),
        ],
    );
    let ready = holder.next_line();
    let holder_pid = ready.strip_prefix("READY pid=").unwrap().to_string();

    let mut intruder = Helper::spawn("try-once", &root, &[(ENV_COMMAND, "intruder".to_string())]);
    let line = intruder.next_line();
    assert_eq!(
        line,
        format!("HELD code=lock/held reason=process-alive owner_pid={holder_pid}")
    );
    assert!(intruder.wait());

    // The stamp survived the intrusion attempt byte-for-byte.
    let bytes = std::fs::read(root.join("lock.json")).unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("\"command\":\"holder\""));

    assert!(holder.wait(), "clean holder exits released");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dropping_a_lock_with_a_panicking_clock_preserves_the_original_unwind() {
    let root = temp_root("unwind-clock");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["lock_helper_entrypoint", "--exact", "--nocapture"])
        .env(ENV_MODE, "unwind-clock")
        .env(ENV_ROOT, &root)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(root);
    assert!(
        output.status.success(),
        "child {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn lock_from_another_boot(root: &Path) -> (PathBuf, checkpoint_format::JsonObject) {
    use checkpoint_format::{parse_json, JsonValue};

    let mut original = StoreLock::new(root).unwrap();
    original.acquire("original").unwrap();
    let path = original.file().to_path_buf();
    let mut stamp = parse_json(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    let digest = stamp.get("machine_id").and_then(JsonValue::as_str).unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(stamp.get("boot_id").and_then(JsonValue::as_str).is_some());
    assert!(original.release().unwrap());
    stamp.set(
        "boot_id",
        JsonValue::from("00000000-0000-4000-8000-000000000001"),
    );
    stamp.set("started_at", JsonValue::from("1970-01-01T00:00:01.000Z"));
    (path, stamp)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_prior_stamp_held(
    root: &Path,
    path: &Path,
    stamp: checkpoint_format::JsonObject,
    reason: &str,
) {
    use checkpoint_format::{canonicalize, JsonValue};

    let bytes = canonicalize(&JsonValue::Object(stamp)).unwrap();
    std::fs::write(path, &bytes).unwrap();
    let error = StoreLock::new(root).unwrap().acquire("next").unwrap_err();
    assert_eq!(error.code, "lock/held");
    assert_eq!(detail_field(&error.detail, "reason"), reason);
    assert_eq!(std::fs::read(path).unwrap(), bytes.as_bytes());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_cloned_machine_id_cannot_override_a_foreign_hostname() {
    let root = temp_root("cloned-machine-foreign-host");
    let (path, mut stamp) = lock_from_another_boot(&root);
    let host = stamp.get("host").unwrap().as_str().unwrap();
    stamp.set(
        "host",
        checkpoint_format::JsonValue::from(format!("{host}-clone")),
    );
    assert_prior_stamp_held(&root, &path, stamp, "foreign-host");
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_matching_stamp_that_started_after_this_boot_is_held() {
    let root = temp_root("cloned-machine-current-start");
    let (path, mut stamp) = lock_from_another_boot(&root);
    stamp.set(
        "started_at",
        checkpoint_format::JsonValue::from("2099-01-01T00:00:00.000Z"),
    );
    assert_prior_stamp_held(&root, &path, stamp, "process-alive");
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn only_a_matching_machine_can_reclaim_a_previous_boot() {
    use checkpoint_format::{canonicalize, JsonValue};

    let root = temp_root("previous-boot");
    let (path, prior) = lock_from_another_boot(&root);
    let mut foreign = prior.clone();
    foreign.set("machine_id", JsonValue::from("1".repeat(64)));
    let mut legacy_prior = prior.clone();
    legacy_prior.remove("machine_id");
    assert_prior_stamp_held(&root, &path, foreign, "foreign-host");
    assert_prior_stamp_held(&root, &path, legacy_prior, "process-alive");

    std::fs::write(&path, canonicalize(&JsonValue::Object(prior)).unwrap()).unwrap();
    let mut next = StoreLock::new(&root).unwrap();
    next.acquire("next")
        .expect("the old boot was on this machine");
    assert!(next
        .notices()
        .iter()
        .any(|notice| notice.kind == "stale-lock-reclaimed"));
    assert!(next.release().unwrap());
    std::fs::remove_dir_all(root).unwrap();
}

/// FOREIGN HOSTNAME → lock/held REGARDLESS of pid liveness: we cannot see
/// another machine's process table, and guessing is how two writers end up
/// in one store.
#[test]
fn foreign_host_is_refused_live_or_dead() {
    let root = temp_root("foreign");
    for pid in [i64::from(std::process::id()), 0x7FFF_FFF0] {
        write_stamp(
            &root,
            pid,
            "other-host",
            "2020-01-01T00:00:00.000Z",
            "theirs",
        );
        let mut probe = Helper::spawn("try-once", &root, &[(ENV_COMMAND, "intruder".to_string())]);
        let line = probe.next_line();
        assert!(
            line.starts_with("HELD code=lock/held reason=foreign-host"),
            "pid {pid}: got {line}"
        );
        assert!(probe.wait(), "refused probe exits cleanly");
        assert!(root.join("lock.json").exists(), "foreign lock not removed");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// UNREADABLE OWNER: refused while FRESH (someone may be writing it right
/// now), reclaimed LOUDLY past the grace window — never refused forever
/// (the bricking defect), never stolen instantly (the two-writer defect).
#[test]
fn unreadable_lock_fresh_refused_then_reclaimed_after_grace() {
    let root = temp_root("unreadable");

    // Exactly what a mid-stamp kill used to leave.
    std::fs::write(root.join("lock.json"), b"").unwrap();

    // Fresh: refused with the typed reason and the retry window.
    let mut too_soon = StoreLock::new(&root).unwrap();
    let err = too_soon.acquire("too-soon").unwrap_err();
    assert_eq!(err.code, "lock/held");
    assert_eq!(
        err.detail.get("reason"),
        Some(&checkpoint_format::JsonValue::from("unreadable-lock-fresh"))
    );
    assert!(err.detail.contains_key("retry_after_ms"));
    assert!(root.join("lock.json").exists());

    // Stale (backdate past the grace): reclaimed, loudly.
    backdate_mtime(&root.join("lock.json"));
    let mut late = StoreLock::new(&root).unwrap();
    late.acquire("after-grace").unwrap();
    assert!(late
        .notices()
        .iter()
        .any(|notice| notice.kind == "unreadable-lock-reclaimed"));
    assert!(late.release().unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

fn backdate_mtime(path: &Path) {
    use std::fs::FileTimes;
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(old)).unwrap();
}

/// RELEASE NEEDS OWNERSHIP (`lock-release-steals` mutant law): process A's
/// handle must NOT remove a stamp that is no longer A's on disk — even when
/// pid AND host still match — because started_at does not.
#[test]
fn release_never_deletes_another_owners_stamp() {
    let root = temp_root("ownership");

    // A acquires through a REAL subprocess (so the ownership comparison is
    // cross-process honest), then the stamp on disk is rewritten so only
    // started_at differs.
    let mut holder = Helper::spawn(
        "hold",
        &root,
        &[
            (ENV_COMMAND, "original-owner".to_string()),
            (ENV_HOLD_MS, "4000".to_string()),
        ],
    );
    assert!(holder.next_line().starts_with("READY pid="));

    // Rewrite the stamp while preserving the evidence that lets a future
    // contender prove this process was local.
    let path = root.join("lock.json");
    let mut stamp = checkpoint_format::parse_json(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    stamp.set("started_at", "1999-12-31T23:59:59.999Z".into());
    stamp.set("command", "rewritten".into());
    std::fs::write(
        &path,
        checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(stamp)).unwrap(),
    )
    .unwrap();

    // While the holder is STILL ALIVE, a fresh opener refuses process-alive
    // against the rewritten stamp.
    let mut probe = Helper::spawn(
        "try-once",
        &root,
        &[(ENV_COMMAND, "next-writer".to_string())],
    );
    let line = probe.next_line();
    assert!(
        line.starts_with("HELD code=lock/held reason=process-alive"),
        "got {line}"
    );
    assert!(probe.wait(), "refused probe exits cleanly");

    // The holder exits after its hold; its release() compared stamps, saw
    // somebody else's bytes, and REFUSED to delete them.
    assert!(holder.wait(), "holder exits cleanly");
    let bytes = std::fs::read(root.join("lock.json")).expect("the survivor stamp remains");
    assert!(
        String::from_utf8_lossy(&bytes).contains("\"command\":\"rewritten\""),
        "another owner's lock survived our release"
    );

    // Cleanup reclaims the survivor the honest way: its pid died with the
    // holder, so a fresh opener stale-reclaims and releases cleanly.
    let mut cleanup = StoreLock::new(&root).unwrap();
    cleanup
        .acquire("cleanup")
        .expect("dead-pid survivor is reclaimable");
    assert!(cleanup.release().unwrap());
    let _ = std::fs::remove_dir_all(&root);

    // CONTROL, in-process shape of the same law: the notice datum fires and
    // the foreign bytes survive when release() refuses here.
    let root2 = temp_root("ownership-inproc");
    let mut lock = StoreLock::new(&root2).unwrap();
    lock.acquire("mine").unwrap();
    let theirs = r#"{"command":"theirs","host":"other-host","pid":424242,"started_at":"2000-01-01T00:00:00.000Z"}"#;
    std::fs::write(root2.join("lock.json"), theirs).unwrap();
    assert!(!lock.release().unwrap());
    assert!(lock
        .notices()
        .iter()
        .any(|notice| notice.kind == "lock-not-ours-at-release"));
    assert_eq!(
        std::fs::read(root2.join("lock.json")).unwrap(),
        theirs.as_bytes()
    );
    let _ = std::fs::remove_dir_all(&root2);
}

fn hostname_of_stamp(root: &Path) -> String {
    let bytes = std::fs::read_to_string(root.join("lock.json")).unwrap();
    let parsed = checkpoint_format::parse_json(&bytes).unwrap();
    match parsed.as_object().unwrap().get("host").cloned().unwrap() {
        checkpoint_format::JsonValue::Str(host) => host,
        other => panic!("host field: {other:?}"),
    }
}

/// BOOTSTRAP CONTENTION RETRY: a loser
/// waits out a live holder within the bounded deadline and then completes —
/// adopting whatever is on disk instead of minting a second identity.
#[test]
fn bootstrap_waits_out_a_holder_within_the_deadline() {
    let root = temp_root("bootstrap-retry");
    let mut holder = StoreLock::new(&root).unwrap();
    holder.acquire("open-store-simulation").unwrap();

    let waiter = {
        let root = root.clone();
        std::thread::spawn(move || {
            init_store(&root, "proj", "root", || 1_787_000_000_000).map(|outcome| outcome.created)
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !waiter.is_finished(),
        "the loser must be WAITING, not failing"
    );
    assert!(holder.release().unwrap());

    let created = waiter
        .join()
        .unwrap()
        .expect("loser completes after release");
    assert!(created, "the waiting opener did the bootstrap itself");
    assert!(!root.join("lock.json").exists(), "no lock leaks past init");
    let _ = std::fs::remove_dir_all(&root);
}

/// And PAST the deadline the real lock failure surfaces — waiting forever
/// would be its own way of bricking a store.
#[test]
fn bootstrap_surfaces_the_lock_error_past_the_deadline() {
    let root = temp_root("bootstrap-deadline");
    let mut holder = StoreLock::new(&root).unwrap();
    holder.acquire("held-past-deadline").unwrap();

    let started = std::time::Instant::now();
    let outcome = init_store(&root, "proj", "root", || 1_787_000_000_000);
    let elapsed = started.elapsed();

    let err = match outcome {
        Ok(_) => panic!("timeout must propagate the real lock error"),
        Err(err) => err,
    };
    assert_eq!(err.code, "lock/held", "got {:?}", err.code);
    assert!(
        elapsed >= Duration::from_millis(5_000),
        "the bounded wait must actually bound ({elapsed:?})"
    );
    assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");

    assert!(holder.release().unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Witnessed release / reclaim races (pause seams)
// ---------------------------------------------------------------------------

/// Arm the child's pause seam at `point`; returns (env, signal, release) so
/// the parent can rendezvous with the paused window deterministically.
fn pause_env(root: &Path, point: &str) -> (Vec<(&'static str, String)>, PathBuf, PathBuf) {
    let signal = root.join("pause.signal");
    let release = root.join("pause.release");
    let env = vec![
        ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1".to_string()),
        ("CHECKPOINT_PAUSE_AT", point.to_string()),
        ("CHECKPOINT_PAUSE_RELEASE", release.display().to_string()),
        ("CHECKPOINT_PAUSE_SIGNAL", signal.display().to_string()),
    ];
    (env, signal, release)
}

fn wait_for_file(path: &Path) {
    let started = std::time::Instant::now();
    while !path.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "child never reached its pause point ({})",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// THE STALE-RECLAIM RACE: two contenders both judge the same dead-pid lock
/// stale. The FAST one reclaims and publishes its own fresh lock; the SLOW
/// one (paused between judgement and removal) must remove exactly the lock
/// it judged — which is gone — and NOT the fast one's fresh lock by name.
/// Before the witnessed reclaim the slow contender unlinked `lock.json`
/// blind and walked in beside a live holder.
#[test]
fn slow_stale_reclaimer_never_deletes_the_fast_ones_fresh_lock() {
    let root = temp_root("reclaim-race");
    let mut original = Helper::spawn("hold", &root, &[(ENV_HOLD_UNTIL_EOF, "1".to_string())]);
    assert!(original.next_line().starts_with("READY pid="));
    original.kill();
    assert!(!original.wait());

    let (mut env, signal, release) = pause_env(&root, "lock:stale-judged-before-reclaim");
    env.push((ENV_COMMAND, "slow-contender".to_string()));
    env.push((ENV_HOLD_MS, "50".to_string()));
    let mut slow = Helper::spawn("try-once", &root, &env);
    wait_for_file(&signal);

    // The fast contender wins the reclaim and takes a fresh lock.
    std::fs::remove_file(root.join("lock.json")).unwrap();
    let mut fast = StoreLock::new(&root).unwrap();
    fast.acquire("fast-contender").unwrap();
    let fresh = std::fs::read(root.join("lock.json")).unwrap();

    std::fs::write(&release, b"go").unwrap();
    let line = slow.next_line();
    assert!(
        line.starts_with("HELD code=lock/held reason=process-alive"),
        "the slow contender must see the fast holder as live, got {line}"
    );
    assert!(slow.wait());
    assert_eq!(
        std::fs::read(root.join("lock.json")).unwrap(),
        fresh,
        "the fast holder's fresh lock survived the slow reclaimer"
    );
    assert!(fast.release().unwrap(), "the fast holder still releases");
    assert!(!root.join("lock.json").exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// THE RELEASE RACE: the holder has verified the name is its own stamp and
/// is about to remove it; meanwhile a contender that judged the lock stale
/// replaces it with a fresh lock (new inode). Release must leave the
/// replacement alone, report `lock-not-ours-at-release`, and not error.
#[test]
fn release_leaves_a_lock_swapped_in_after_the_ownership_check() {
    let root = temp_root("release-race");
    let (mut env, signal, release) = pause_env(&root, "lock:release-verified-before-remove");
    env.push((ENV_COMMAND, "original".to_string()));
    env.push((ENV_HOLD_MS, "50".to_string()));
    let mut holder = Helper::spawn("hold", &root, &env);
    assert!(holder.next_line().starts_with("READY "));
    wait_for_file(&signal);
    // The lock pause points announce the paused process's pid.
    let pid_field = format!("\"pid\":{}", holder.child.id());
    let started = std::time::Instant::now();
    loop {
        let row = std::fs::read_to_string(&signal).unwrap_or_default();
        if row.ends_with('\n') {
            assert!(
                row.contains(&pid_field),
                "signal row {row:?} lacks {pid_field}"
            );
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "signal row never completed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // A different inode appears at the name (rename over, like a publish).
    let host = hostname_of_stamp(&root);
    let theirs = format!(
        "{{\"command\":\"theirs\",\"host\":\"{host}\",\"pid\":{},\"started_at\":\"2001-01-01T00:00:00.000Z\"}}",
        std::process::id()
    );
    let staging = root.join("swap.tmp");
    std::fs::write(&staging, &theirs).unwrap();
    std::fs::rename(&staging, root.join("lock.json")).unwrap();

    std::fs::write(&release, b"go").unwrap();
    assert_eq!(holder.next_line(), "RELEASED released=false");
    assert!(holder.wait(), "refused release is not a crash");
    assert_eq!(
        std::fs::read(root.join("lock.json")).unwrap(),
        theirs.as_bytes(),
        "the other holder's lock survived our release"
    );
    let _ = std::fs::remove_dir_all(&root);
}
