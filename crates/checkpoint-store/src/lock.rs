//! The cross-platform per-store single-writer lock — port of
//! `packages/checkpoint-engine/src/lock.mjs` (GATE3-INTERFACES.md §Locking
//! pins, BINDING).
//!
//! The lock SERIALIZES COMMANDS ONLY (`src/lock.mjs:1-5`): it makes no claim
//! that the world stands still while work runs. Reads stay lock-free.
//!
//! # Protocol (exactly the JS shape)
//!
//! Stamp `{pid, host, command, started_at}` serialized as CANONICAL JSON
//! (checkpoint-format; documented divergence: the JS writes plain
//! `JSON.stringify` insertion order — the field SET is identical, the byte
//! order is the canonical sorted form everything else in this rebuild
//! speaks).
//!
//! Acquire (`StoreLock::acquire`, ≤2 attempts exactly like the JS loop):
//!
//! 1. stage the stamp under `<root>/tmp/` — exclusive create (`wx`) + file
//!    fsync THROUGH the rooted authority
//!    ([`PlatformRootedDir::stage_named_publication`] →
//!    `create_staging`/`sync_all`);
//! 2. **`link(staging → <root>/lock.json)`** is the atomic claim: `EEXIST`
//!    means held. Never an O_EXCL shortcut, never a create-then-fill — the
//!    lock file is never observably empty (`src/lock.mjs:99-116`);
//! 3. fsync the store-root directory (POSIX; honest no-op on Windows);
//! 4. sweep the staging file through the pinned tmp handle.
//!
//! Contention on EEXIST, in the JS order (`src/lock.mjs:130-176`):
//!
//! - owner vanished between link and read → retry once;
//! - UNREADABLE owner refused while FRESH (< [`UNREADABLE_LOCK_GRACE_MS`]
//!   since the file's mtime), reclaimed LOUDLY (notice datum) after — an
//!   unreadable lock must not brick the store forever, and stealing it
//!   instantly must not put two writers in one store;
//! - foreign hostname or LIVE local pid → typed refusal `lock/held` with
//!   machine-readable `reason` (`foreign-host` / `process-alive`);
//! - DEAD local pid → stale reclaim with a loud `stale-lock-reclaimed`
//!   notice RETURNED TO THE CALLER (data, never stderr);
//! - two consecutive failed attempts → `lock/contended`.
//!
//! Release ([`StoreLock::release`]) re-reads `lock.json` and compares
//! pid+host+started_at against OWN stamp before removing — never delete a
//! lock you no longer own (the `lock-release-steals` mutant law). The
//! removal itself is WITNESSED, on release and on stale-reclaim alike: the
//! inode pinned at claim time (release) or at judgement time (reclaim) is
//! the only thing that may be removed, via the same
//! `stage_witnessed_removal` transition the GC lock uses. A lock that was
//! swapped at the name between check and removal (a slower contender that
//! also judged the old lock stale) is left in place and reported
//! (`lock-not-ours-at-release` notice on release; a retry on reclaim). There is
//! NO reentrancy: a second `acquire` in the same process sees its own LIVE
//! pid and refuses `lock/held` / `process-alive`, exactly like the JS
//! `lawEveryMutatingVerbTakesTheStoreLock` gate demands ("no re-entrancy
//! exemption, and there must not be").
//!
//! # Mutual exclusion of the name changes (the guard)
//!
//! `lock.json` is created by `link()` and removed by a witnessed rename. The
//! removal checks, by inode, that the name still denotes the file that was
//! judged stale (or is ours) and then renames it: two steps, so a waiter that
//! judged the same dead lock could be descheduled between them, wake after
//! another waiter had installed its FRESH lock, and rename that one away
//! (two holders). Every CHANGE to the name therefore happens while holding an
//! OS advisory lock (`flock` on Unix, `LockFileEx` on Windows, through
//! `File::try_lock`) on a second, never-renamed, never-removed file,
//! `lock.guard`. The three changes are the claim (`link`), the stale reclaim
//! and the release. The proof: the guard is exclusive among every process
//! that runs this code, it is released by the kernel when its holder dies
//! (no stale guard exists), and it is held only across the check-and-act of
//! a change, so while one process holds it the name cannot change under it:
//! the inode check and the rename are atomic with respect to every other
//! change. A waiter that judged a stale lock earlier simply finds, under the
//! guard, a different inode at the name and loses (retries). The JSON lock
//! file remains the holder record, the foreign-host signal and what other
//! tools read. Binaries from before the guard do not take it, so a fleet that
//! mixes them keeps the old, narrow window until every writer is upgraded.
//!
//! Bootstrap contention retry (JS `store.mjs:1410-1440`) lives at its call
//! site in [`crate::init`]: bounded wait (5 s), retry ONLY `lock/held`,
//! 25 ms backoff, config RE-READ between attempts.
//!
//! # Platform divergences (classified)
//!
//! - **link/remove**: checkpoint-fs exposes no hard-link primitive on its
//!   rooted authority (fs lane scope), so the CLAIM effect runs through
//!   cross-platform `std::fs::hard_link` on paths INSIDE the witnessed
//!   store root (RELEASE and RECLAIM are witnessed renames through the
//!   rooted authority, never unlink-by-name), while staging, reading, and
//!   metadata stay on
//!   [`PlatformRootedDir`]. `hard_link` is CreateHardLinkW on Windows —
//!   the same primitive Node's `fs.link` uses there. Reported to the
//!   conductor as an fs-lane follow-up.
//! - **hostname**: linux reads `/proc/sys/kernel/hostname` (fallback
//!   `/etc/hostname`); Windows reads `COMPUTERNAME` (documented honesty
//!   gap: an environment variable, not a syscall — std offers no stable
//!   gethostname); any failure is the typed refusal `lock/host-unavailable`
//!   rather than a guessed identity. Non-linux-unix (macOS today) refuses
//!   typed, matching the platform's fail-closed fs posture.
//! - **pid liveness** (`process_alive`, the unix `kill(pid,0)`-class):
//!   - *linux*: `/proc/<pid>` existence via std — Linux-honest. Divergence
//!     from `kill(pid,0)`: EPERM cannot be distinguished (a hidepid=2
//!     procfs would HIDE a foreign-user process and misread it dead), and
//!     zombies read as alive. Both err toward "alive" = never steal, the
//!     safe direction.
//!   - *windows*: no unsafe and no new deps are permitted here, so
//!     existence is probed by spawning `tasklist /FI "PID eq <pid>"`; a
//!     probe FAILURE is classified ALIVE (fail-safe: refuse, never steal).
//!   - *other unix*: `ps -p <pid>` with the same fail-safe classification.
//! - **dir fsync**: POSIX-real on unix; Windows skips it (there is no
//!   directory fsync — the same honest `Ok(false)` the fs backend pins).
//!
//! # Seams added (names for conductor registration)
//!
//! The exhaustive-list law lives in `crate::seam` (crash points) — NOT
//! here; this module declares its own pause-point vocabulary until the
//! conductor registers it:
//!
//! - `open-store:pre-lock-read` — the JS `pausePoint` analog
//!   (`store.mjs:1408`), fired by [`pause_point`] just before init's
//!   bootstrap lock window. Port of `src/pause-points.mjs`: armed only by
//!   BOTH `CHECKPOINT_ALLOW_PAUSE_POINTS=1` and `CHECKPOINT_PAUSE_AT=<name>`,
//!   released by the `CHECKPOINT_PAUSE_RELEASE` file, announced through
//!   `CHECKPOINT_PAUSE_SIGNAL`, bounded-wait, loud timeout.

use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::{
    canonical_bytes, parse_json, parse_json_bytes, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::error::io as io_err;
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};

use crate::rand::{default_source, try_staging_name};

/// How long an UNREADABLE lock must sit untouched before it can be reclaimed
/// (`UNREADABLE_LOCK_GRACE_MS`, `src/lock.mjs:25`).
pub const UNREADABLE_LOCK_GRACE_MS: u64 = 10_000;

/// The lock file name (`path.join(storeRoot, "lock.json")`).
pub const LOCK_FILE: &str = "lock.json";

/// Default bounded bootstrap contention wait (`bootstrapWaitMs ?? 5_000`,
/// `store.mjs:1414`).
pub(crate) const DEFAULT_BOOTSTRAP_WAIT_MS: u64 = 5_000;

/// The never-renamed file whose OS lock serialises changes to `lock.json`.
pub const GUARD_FILE: &str = "lock.guard";
/// A guard is held for the length of one inode check and one rename; a holder
/// that does not let go in this long is stuck, and the caller refuses
/// `lock/held` (which the waiting acquire retries) rather than hang.
const GUARD_WAIT: Duration = Duration::from_secs(10);
/// A release that finds the guard held waits only this long: the verb's work
/// is done, and a stuck guard holder must not keep it from reporting.
const RELEASE_GUARD_WAIT: Duration = Duration::from_secs(2);

/// The held OS lock on [`GUARD_FILE`]; released on drop (and by the kernel if
/// the process dies first).
struct Guard(std::fs::File);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Take the guard through `authority` (the same rooted handle the lock file
/// is changed through, so a swapped store root cannot redirect it), waiting
/// at most `wait` (the caller caps it at the lock timeout it has left; one
/// attempt is always made).
fn take_guard(authority: &PlatformRootedDir, wait: Duration) -> Result<Guard, CheckpointError> {
    // Create it once, ever; losing the creation race is fine.
    authority.create_file_exclusive_durable(GUARD_FILE, b"")?;
    let file = match authority.open_regular_file(GUARD_FILE) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return Err(refusal(
                "lock/custody-uncertain",
                "the store's lock guard vanished while it was being opened",
                JsonObject::new(),
            ))
        }
        // A symlink, directory or special file where the guard belongs: safe
        // (nothing is followed or locked) but every writer is stuck until a
        // person clears it, so say exactly what and how.
        Err(error) if error.code == "fs/type-mismatch" => {
            return Err(refusal(
                "lock/guard-unusable",
                format!(
                    "{GUARD_FILE} in the store directory is not a regular file, so the store \
                     lock cannot be taken"
                ),
                JsonObject::from([
                    ("path", JsonValue::from(GUARD_FILE)),
                    (
                        "recover",
                        JsonValue::from(format!(
                            "remove {GUARD_FILE} from the store directory if no ckpt process is \
                             running; it is recreated empty on the next run"
                        )),
                    ),
                ]),
            ));
        }
        Err(error) => return Err(error),
    };
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Guard(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                if started.elapsed() >= wait {
                    return Err(lock_held(
                        "another process is changing the store lock and did not finish",
                        [
                            ("reclaimable", JsonValue::Bool(false)),
                            ("reason", JsonValue::from("guard-busy")),
                        ],
                    ));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(io_err(error, "lock the store guard", GUARD_FILE));
            }
        }
    }
}

/// How long a verb waits for a busy store lock when its caller does not say:
/// the `ckpt` default (`--lock-timeout`, `CKPT_LOCK_TIMEOUT`).
pub const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(30);

/// First and largest pause between two claim attempts of a waiting acquire.
const BACKOFF_START: Duration = Duration::from_millis(10);
const BACKOFF_CAP: Duration = Duration::from_millis(500);

thread_local! {
    /// Warnings raised after a verb's work was already done (a release that
    /// could not take the guard); the caller prints them. See
    /// [`take_late_warnings`].
    static LATE_WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The calling thread's lock-wait policy; see [`set_lock_wait`].
    static LOCK_WAIT: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// Drain the warnings this thread's lock releases raised after the work they
/// bracketed had succeeded, so the work's result stays the result and the
/// caller can still say what happened.
pub fn take_late_warnings() -> Vec<String> {
    LATE_WARNINGS.with(|warnings| std::mem::take(&mut *warnings.borrow_mut()))
}

/// The lock-wait policy in force on this thread: `None` refuses a held lock
/// immediately (`lock/held`, the library default, which tests and embedders
/// rely on); `Some(limit)` retries with exponential backoff and jitter until
/// `limit` has passed, then refuses `lock/timeout`.
pub fn lock_wait() -> Option<Duration> {
    LOCK_WAIT.with(Cell::get)
}

/// Restores the previous lock-wait policy when dropped.
#[must_use = "the policy reverts as soon as the guard is dropped"]
pub struct LockWaitGuard(Option<Duration>);

impl Drop for LockWaitGuard {
    fn drop(&mut self) {
        LOCK_WAIT.with(|cell| cell.set(self.0));
    }
}

/// Set the lock-wait policy of the CALLING THREAD until the guard drops.
/// Every verb takes the store lock on the thread that runs it, so the CLI
/// sets this once per command; a lock taken on another thread keeps that
/// thread's own policy (the default, no waiting).
pub fn set_lock_wait(wait: Option<Duration>) -> LockWaitGuard {
    LockWaitGuard(LOCK_WAIT.with(|cell| cell.replace(wait)))
}

/// Pause-point vocabulary declared by THIS module until the conductor
/// registers the names in the seam lists (see the module doc).
pub const PAUSE_POINTS: &[&str] = &[
    "open-store:pre-lock-read",
    // A contender has JUDGED the lock at the name stale/unreadable (and holds
    // a witness on exactly that inode) but has not yet removed it.
    "lock:stale-judged-before-reclaim",
    // A holder has verified the lock at the name is still its own stamp but
    // has not yet removed it.
    "lock:release-verified-before-remove",
];

const ENV_PAUSE_ALLOW: &str = "CHECKPOINT_ALLOW_PAUSE_POINTS";
const ENV_PAUSE_AT: &str = "CHECKPOINT_PAUSE_AT";
const ENV_PAUSE_RELEASE: &str = "CHECKPOINT_PAUSE_RELEASE";
const ENV_PAUSE_SIGNAL: &str = "CHECKPOINT_PAUSE_SIGNAL";

/// Read budget for one lock stamp (a fixed four-field object; tiny by law).
const STAMP_BUDGET: ByteBudget = ByteBudget::custom("lock-stamp", 4096);

/// What one acquire wrote: the ownership identity compared at release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockStamp {
    pub pid: i64,
    pub host: String,
    pub command: String,
    pub started_at: String,
}

impl LockStamp {
    fn canonical_bytes(&self) -> Result<Vec<u8>, CheckpointError> {
        canonical_bytes(&JsonValue::Object(JsonObject::from([
            ("command", JsonValue::from(self.command.as_str())),
            ("host", JsonValue::from(self.host.as_str())),
            ("pid", JsonValue::Int(self.pid)),
            ("started_at", JsonValue::from(self.started_at.as_str())),
        ])))
    }
}

/// Another holder's stamp as READ from disk. Any parse failure collapses to
/// `unreadable: true` — an unparseable lock is a LOCK, never "no lock here"
/// (`src/lock.mjs:76-86`).
#[derive(Debug, Clone)]
struct OwnerStamp {
    pid: Option<i64>,
    host: Option<String>,
    started_at: Option<String>,
    /// The holder's process start time as the OS counts it, when it
    /// recorded one: a live pid with a DIFFERENT start time is a reused pid.
    pid_start: Option<String>,
    /// The holder's pid namespace, when it recorded one (Linux): a pid from
    /// another namespace cannot be looked up here.
    pid_ns: Option<String>,
    /// The boot the holder ran in (Linux `boot_id`): a stamp from another
    /// boot on this host is a dead holder, every process of that boot being
    /// gone.
    boot_id: Option<String>,
    unreadable: bool,
}

/// A loud fact handed back to the caller (data, never text): the JS notice
/// shapes `{kind, ...}` of `src/lock.mjs`.
#[derive(Debug, Clone)]
pub struct LockNotice {
    /// `stale-lock-reclaimed` | `unreadable-lock-reclaimed` |
    /// `lock-not-ours-at-release`.
    pub kind: &'static str,
    /// The remaining fields of the JS notice row.
    pub detail: JsonObject,
}

/// Builder-side injectables for tests (grace window, host identity, clock).
/// Production constructs with [`StoreLock::new`] alone.
pub struct StoreLock {
    root: PathBuf,
    file: PathBuf,
    host: String,
    now_epoch_ms: Box<dyn Fn() -> u64 + Send>,
    unreadable_grace: Duration,
    held: bool,
    stamp: Option<LockStamp>,
    /// The exact bytes this acquire wrote to `lock.json` (the stamp plus the
    /// process identity); what release must find there to call it ours.
    payload: Option<Vec<u8>>,
    notices: Vec<LockNotice>,
    authority: Option<PlatformRootedDir>,
    lock_witness: Option<checkpoint_fs::RemovalWitness>,
    /// While a waiting acquire is running: when its budget ends. A guard
    /// wait is capped at what is left of it.
    deadline: Option<Instant>,
}

impl StoreLock {
    /// A lock over the store rooted at `root`, stamped with THIS process's
    /// pid and THIS host's identity (`new StoreLock(storeRoot)`,
    /// `src/lock.mjs:48`). The root directory itself must exist or be
    /// creatable; [`Self::acquire`] ensures it exactly like the JS
    /// `ensureDir(path.dirname(this.#file))`.
    pub fn new(root: &Path) -> Result<Self, CheckpointError> {
        Ok(StoreLock {
            root: root.to_path_buf(),
            file: root.join(LOCK_FILE),
            host: host_name()?,
            now_epoch_ms: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or_default()
            }),
            unreadable_grace: Duration::from_millis(UNREADABLE_LOCK_GRACE_MS),
            held: false,
            stamp: None,
            payload: None,
            notices: Vec::new(),
            authority: None,
            lock_witness: None,
            deadline: None,
        })
    }

    pub(crate) fn new_on_authority(
        root: &Path,
        authority: &PlatformRootedDir,
    ) -> Result<Self, CheckpointError> {
        let mut lock = Self::new(root)?;
        lock.authority = Some(authority.try_clone()?);
        Ok(lock)
    }

    /// Override the host identity (tests simulate foreign holders by writing
    /// stamps for OTHER hosts; this override exists so a test can pin the
    /// LOCAL side deterministically).
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// Inject the clock for `started_at` stamps (tests).
    pub fn with_now_epoch_ms(mut self, now: impl Fn() -> u64 + Send + 'static) -> Self {
        self.now_epoch_ms = Box::new(now);
        self
    }

    /// Shrink the unreadable-lock grace window (tests; production keeps
    /// [`UNREADABLE_LOCK_GRACE_MS`]).
    pub fn with_unreadable_grace_ms(mut self, ms: u64) -> Self {
        self.unreadable_grace = Duration::from_millis(ms);
        self
    }

    /// How long a guard wait may last now: the usual bound, never more than
    /// what is left of a waiting acquire's budget.
    fn guard_wait(&self) -> Duration {
        match self.deadline {
            Some(deadline) => GUARD_WAIT.min(deadline.saturating_duration_since(Instant::now())),
            None => GUARD_WAIT,
        }
    }

    /// The lock file's path.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The host identity this instance stamps with.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Loud facts accumulated by acquires and releases so far.
    pub fn notices(&self) -> &[LockNotice] {
        &self.notices
    }

    /// Acquire the lock for `command` (`src/lock.mjs:88-180`). At most two
    /// claim attempts; every reclaim is recorded as a notice datum.
    pub fn acquire(&mut self, command: &str) -> Result<(), CheckpointError> {
        // JS ensureDir(path.dirname(this.#file)) — the store root itself.
        if self.authority.is_none() {
            std::fs::create_dir_all(&self.root)
                .map_err(|e| io_err(e, "ensure store root", &self.root.display().to_string()))?;
        }

        let stamp = LockStamp {
            pid: i64::from(std::process::id()),
            host: self.host.clone(),
            command: command.to_string(),
            started_at: crate::init::iso_ms_utc((self.now_epoch_ms)() as i64),
        };
        let payload = stamp_payload(&stamp)?;

        for _attempt in 0..2 {
            match self.claim(&payload)? {
                ClaimOutcome::Acquired(witness) => {
                    self.held = true;
                    self.lock_witness = witness;
                    self.stamp = Some(stamp);
                    self.payload = Some(payload);
                    return Ok(());
                }
                ClaimOutcome::Held => {}
            }

            // On the plain path the judgement is made FROM a pinned inode
            // (`judged`), so any later removal can be bound to exactly the
            // lock that was judged; the GC path carries its own witness.
            let (owner, judged) = self.observe_owner()?;
            let Some(owner) = owner else {
                continue; // vanished between the two calls; retry once (lock.mjs:131)
            };

            if owner.unreadable {
                // AN UNREADABLE LOCK MUST NOT BRICK THE STORE FOREVER
                // (lock.mjs:133-160): refused while fresh, reclaimed loudly
                // past the grace window.
                let age = self.unreadable_age_ms(judged.as_ref());
                if age.is_some_and(|age| age as u128 >= self.unreadable_grace.as_millis()) {
                    let age_ms = age.unwrap_or_default();
                    let notice = LockNotice {
                        kind: "unreadable-lock-reclaimed",
                        detail: JsonObject::from([
                            ("age_ms", JsonValue::Int(age_ms as i64)),
                            (
                                "at",
                                JsonValue::from(crate::init::iso_ms_utc(
                                    (self.now_epoch_ms)() as i64
                                )),
                            ),
                        ]),
                    };
                    // Notice only if THIS contender actually removed the
                    // judged lock; a lost race is just a retry.
                    if self.reclaim_judged(judged)? {
                        self.notices.push(notice);
                    }
                    continue;
                }
                return Err(lock_held(
                    format!(
                        "store lock at {} is unreadable and still fresh ({})",
                        self.file.display(),
                        age.map(|a| format!("{a}ms")).unwrap_or_else(|| "?".into())
                    ),
                    [
                        ("owner", stamp_value(&owner)),
                        ("reclaimable", JsonValue::Bool(false)),
                        ("reason", JsonValue::from("unreadable-lock-fresh")),
                        (
                            "retry_after_ms",
                            JsonValue::Int(self.unreadable_grace.as_millis() as i64),
                        ),
                    ],
                ));
            }

            let foreign = owner.host.as_deref() != Some(self.host.as_str());
            let alive = !foreign && !owner_provably_dead(&owner);
            if foreign || alive {
                return Err(lock_held(
                    format!(
                        "store is locked by pid {} on {}",
                        owner
                            .pid
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "?".into()),
                        owner.host.as_deref().unwrap_or("?")
                    ),
                    [
                        ("owner", stamp_value(&owner)),
                        ("reclaimable", JsonValue::Bool(false)),
                        (
                            "reason",
                            JsonValue::from(if foreign {
                                "foreign-host"
                            } else {
                                "process-alive"
                            }),
                        ),
                    ],
                ));
            }

            // DEAD LOCAL PID → stale reclaim, loudly (lock.mjs:171-176).
            let notice = LockNotice {
                kind: "stale-lock-reclaimed",
                detail: JsonObject::from([
                    ("owner", stamp_value(&owner)),
                    (
                        "at",
                        JsonValue::from(crate::init::iso_ms_utc((self.now_epoch_ms)() as i64)),
                    ),
                ]),
            };
            // Remove EXACTLY the lock judged above (witness identity), not
            // whatever the name holds now: a faster contender may already
            // have reclaimed it and published its own fresh lock.
            if self.reclaim_judged(judged)? {
                self.notices.push(notice);
            }
        }

        Err(refusal(
            "lock/contended",
            "could not acquire the store lock",
            JsonObject::from([("file", JsonValue::from(self.file.display().to_string()))]),
        ))
    }

    /// [`Self::acquire`] that waits for a busy lock. With `wait == None` it
    /// is exactly `acquire` (an immediate `lock/held`). With `Some(limit)` a
    /// `lock/held` or `lock/contended` answer is retried, pausing between
    /// attempts with exponential backoff (from 10 ms, capped at 500 ms) and
    /// jitter so a crowd of waiters does not wake in step, until `limit` has
    /// passed; then the refusal is `lock/timeout`, naming the holder. Stale
    /// locks need no waiting: a dead local owner is reclaimed by the first
    /// attempt. A foreign host's lock is never judged stale, so it is waited
    /// out like any other holder.
    pub fn acquire_waiting(
        &mut self,
        command: &str,
        wait: Option<Duration>,
    ) -> Result<(), CheckpointError> {
        let Some(limit) = wait else {
            return self.acquire(command);
        };
        let started = Instant::now();
        self.deadline = Some(started + limit);
        let mut delay = BACKOFF_START;
        let outcome = loop {
            match self.acquire(command) {
                Err(busy) if matches!(busy.code, "lock/held" | "lock/contended") => {
                    let waited = started.elapsed();
                    if waited >= limit {
                        break Err(lock_timeout(&busy, waited, limit));
                    }
                    std::thread::sleep(jittered(delay).min(limit - waited));
                    delay = (delay * 2).min(BACKOFF_CAP);
                }
                other => break other,
            }
        };
        self.deadline = None;
        outcome
    }

    /// Release ONLY a lock we still own (`src/lock.mjs:192-203`): the file is
    /// read back and the stamp COMPARED — an in-memory belief is not
    /// ownership. `Ok(false)` = nothing was removed (never held, or the stamp
    /// on disk is somebody else's now); the `lock-not-ours-at-release` notice
    /// records it either way.
    pub fn release(&mut self) -> Result<bool, CheckpointError> {
        if !self.held {
            return Ok(false);
        }
        self.held = false;
        let owner = self.read_owner()?;
        let own = self.stamp.clone();
        // MUTANT ANALOG: lock-release-steals — pid+host+started_at must ALL
        // still be ours on disk before this name may be removed.
        let mine = match (&owner, &own) {
            (Some(o), Some(s)) => {
                !o.unreadable
                    && o.pid == Some(s.pid)
                    && o.host.as_deref() == Some(s.host.as_str())
                    && o.started_at.as_deref() == Some(s.started_at.as_str())
            }
            _ => false,
        };
        if !mine {
            self.push_not_ours_notice(&owner);
            return Ok(false);
        }
        if self.authority.is_some() {
            self.remove_lock_file()?;
            return Ok(true);
        }
        // PLAIN PATH: the name-level comparison above is only a pre-check —
        // between it and an unlink-by-name a slower contender (which judged
        // the previous lock stale) can swap in its own fresh lock, and a
        // by-name unlink would delete THAT holder's lock (two holders). So
        // removal is bound to the inode witnessed at claim time: its bytes
        // must still be our stamp, and the rename into the removal
        // transition re-checks that the name still denotes that same inode.
        let authority = PlatformRootedDir::open(&self.root)?;
        let witness = match self.lock_witness.take() {
            Some(witness) => Some(witness),
            None => authority.witness_regular_file(LOCK_FILE)?,
        };
        let payload = self.payload.clone();
        let ours = witness.as_ref().is_some_and(|w| {
            w.read_bounded(STAMP_BUDGET.bytes).ok().as_deref() == payload.as_deref()
        });
        let Some(witness) = witness.filter(|_| ours) else {
            self.push_not_ours_notice(&owner);
            return Ok(false);
        };
        pause_point("lock:release-verified-before-remove");
        authority.ensure_dir_all("tmp")?;
        let transition = format!(
            "tmp/{}",
            try_staging_name(default_source().as_ref(), "lock-release")?
        );
        // The check and the rename of the removal are atomic only against
        // other changes made under the guard. A release that cannot get it
        // must not turn the verb's finished work into an error: it leaves
        // the lock file exactly as it is (our own, complete stamp), says so,
        // and the lock is reclaimed as stale by the next claimant once this
        // process is gone.
        let _guard = match take_guard(&authority, RELEASE_GUARD_WAIT) {
            Ok(guard) => guard,
            Err(error) => {
                self.defer_release(&error);
                return Ok(false);
            }
        };
        match authority.stage_witnessed_removal(LOCK_FILE, &transition, &witness) {
            Ok(Some(staged)) => {
                authority.finish_staged_removal(&staged)?;
                // The transition is a zero-byte husk by now; unlink it
                // best-effort so per-command releases do not litter tmp/.
                // (Failure only leaves the husk; the lock is already gone.)
                let _ = authority.remove_entry(&transition);
                Ok(true)
            }
            // Vanished, or the name now denotes a DIFFERENT inode: not ours
            // any more. Leave whatever is there and say so, loudly.
            Ok(None) => {
                self.push_not_ours_notice(&None);
                Ok(false)
            }
            Err(error) if error.code == "fs/file-identity-changed" => {
                let now = self.read_owner()?;
                self.push_not_ours_notice(&now);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// A release that could not take the guard: record a notice and a late
    /// warning, change nothing on disk.
    fn defer_release(&mut self, error: &CheckpointError) {
        self.notices.push(LockNotice {
            kind: "lock-release-deferred",
            detail: JsonObject::from([
                ("reason", JsonValue::from(error.code)),
                ("message", JsonValue::from(error.message.as_str())),
            ]),
        });
        let message = format!(
            "the store lock could not be released ({}); it is still recorded as held by pid {} \
             and will be reclaimed as stale once this process has exited",
            error.message,
            std::process::id()
        );
        LATE_WARNINGS.with(|warnings| warnings.borrow_mut().push(message));
    }

    /// The `lock-not-ours-at-release` notice datum (`detail.owner` = who is
    /// at the name now, or null when it vanished).
    fn push_not_ours_notice(&mut self, owner: &Option<OwnerStamp>) {
        let held = self
            .stamp
            .as_ref()
            .and_then(|stamp| {
                stamp
                    .canonical_bytes()
                    .ok()
                    .and_then(|bytes| parse_json_bytes(&bytes).ok())
            })
            .unwrap_or(JsonValue::Null);
        self.notices.push(LockNotice {
            kind: "lock-not-ours-at-release",
            detail: JsonObject::from([
                (
                    "owner",
                    match owner {
                        Some(o) => stamp_value(o),
                        None => JsonValue::Null, // vanished; nothing to name
                    },
                ),
                ("held", held),
                (
                    "at",
                    JsonValue::from(crate::init::iso_ms_utc((self.now_epoch_ms)() as i64)),
                ),
            ]),
        });
    }

    /// Plain-path contention read: like [`Self::read_owner`] but ALSO pins
    /// the inode the verdict was read from, so a later reclaim removes
    /// exactly that lock. The GC (authority-bound) path carries its own
    /// witness and gets `None` here.
    fn observe_owner(
        &self,
    ) -> Result<(Option<OwnerStamp>, Option<checkpoint_fs::RemovalWitness>), CheckpointError> {
        if self.authority.is_some() {
            return Ok((self.read_owner()?, None));
        }
        let unreadable = || OwnerStamp {
            pid: None,
            host: None,
            started_at: None,
            pid_start: None,
            pid_ns: None,
            boot_id: None,
            unreadable: true,
        };
        let authority = PlatformRootedDir::open(&self.root)?;
        match authority.witness_regular_file(LOCK_FILE) {
            Ok(None) => Ok((None, None)),
            Ok(Some(witness)) => match witness.read_bounded(STAMP_BUDGET.bytes) {
                // Verdict and witness come from the SAME open handle.
                Ok(bytes) => Ok((Some(parse_stamp(&bytes)), Some(witness))),
                Err(_) => Ok((Some(unreadable()), Some(witness))),
            },
            // Unwitnessable (symlink, directory, I/O): a lock we cannot pin
            // is a lock we cannot reclaim — it routes to the refusal paths.
            Err(_) => Ok((Some(unreadable()), None)),
        }
    }

    /// Stale-reclaim of exactly the judged lock. `Ok(true)` = we removed it;
    /// `Ok(false)` = it was already gone or the name now denotes a different
    /// inode (somebody else reclaimed first) — the caller just retries and
    /// will see the new owner. A missing witness on the plain path fails
    /// closed (`lock/held`): never fall back to unlink-by-name.
    fn reclaim_judged(
        &mut self,
        judged: Option<checkpoint_fs::RemovalWitness>,
    ) -> Result<bool, CheckpointError> {
        if self.authority.is_some() {
            self.remove_lock_file()?;
            return Ok(true);
        }
        let Some(witness) = judged else {
            return Err(lock_held(
                format!(
                    "store lock at {} could not be pinned for a safe reclaim",
                    self.file.display()
                ),
                [
                    ("reclaimable", JsonValue::Bool(false)),
                    ("reason", JsonValue::from("lock-not-witnessable")),
                ],
            ));
        };
        pause_point("lock:stale-judged-before-reclaim");
        let authority = PlatformRootedDir::open(&self.root)?;
        authority.ensure_dir_all("tmp")?;
        let transition = format!(
            "tmp/{}",
            try_staging_name(default_source().as_ref(), "lock-reclaim")?
        );
        // Under the guard no other change to the name can fall between the
        // inode check and the rename: a contender that judged the same lock
        // earlier and lost the race finds a different inode here and loses.
        let _guard = take_guard(&authority, self.guard_wait())?;
        match authority.stage_witnessed_removal(LOCK_FILE, &transition, &witness) {
            Ok(Some(staged)) => {
                authority.finish_staged_removal(&staged)?;
                let _ = authority.remove_entry(&transition);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error) if error.code == "fs/file-identity-changed" => Ok(false),
            Err(error) => Err(error),
        }
    }

    // -- acquire internals ---------------------------------------------------

    /// One claim attempt: stage → link → dir-fsync → sweep
    /// (`src/lock.mjs:98-128`).
    fn claim(&mut self, payload: &[u8]) -> Result<ClaimOutcome, CheckpointError> {
        if let Some(authority) = &self.authority {
            authority.revalidate_binding()?;
            let _guard = take_guard(authority, self.guard_wait())?;
            return if let Some(witness) =
                authority.create_file_exclusive_durable(LOCK_FILE, payload)?
            {
                Ok(ClaimOutcome::Acquired(Some(witness)))
            } else {
                Ok(ClaimOutcome::Held)
            };
        }
        // Staging rides the platform-selected rooted authority: exclusive
        // wx create under tmp/ + file fsync through the pinned handles.
        let authority = PlatformRootedDir::open(&self.root)?;
        let identity = authority.identity();
        let staging = try_staging_name(default_source().as_ref(), "lock")?;
        let staged =
            authority.stage_named_publication("tmp", &staging, payload, PublishOptions::DURABLE)?;

        // THE ATOMIC CLAIM: link(staging → lock.json). EEXIST = held. The
        // fs lane exposes no hard-link primitive yet (see module doc), so
        // the effect runs through std on paths inside the witnessed root —
        // the source name was minted and fsynced THROUGH the authority.
        let staging_path = self.root.join("tmp").join(staged.staging_name());
        let _guard = match take_guard(&authority, self.guard_wait()) {
            Ok(guard) => guard,
            Err(error) => {
                // Our staged stamp must not outlive a claim that never ran.
                staged.discard();
                return Err(error);
            }
        };
        let claimed = std::fs::hard_link(&staging_path, &self.file);
        match claimed {
            Ok(()) => {
                // fsync the store-root dir while the new dirent exists
                // (JS syncDir before the staging sweep).
                sync_root_dir(&self.root)?;
                staged.discard(); // sweep staging THROUGH the pinned tmp handle
                let _ = identity;
                // CUSTODY WITNESS: pin the inode now at the name and prove it
                // carries OUR bytes. Release and stale-reclaim remove by
                // witness (identity re-checked at the rename), never by
                // whatever name happens to resolve later. If the name no
                // longer holds our stamp, a slower contender that had judged
                // the PREVIOUS lock stale already removed us in the window
                // between our link and this open: we do not hold the lock.
                match authority.witness_regular_file(LOCK_FILE)? {
                    Some(witness)
                        if witness.read_bounded(STAMP_BUDGET.bytes).ok().as_deref()
                            == Some(payload) =>
                    {
                        Ok(ClaimOutcome::Acquired(Some(witness)))
                    }
                    _ => Ok(ClaimOutcome::Held),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                staged.discard();
                Ok(ClaimOutcome::Held)
            }
            Err(e) => {
                staged.discard();
                Err(io_err(e, "claim lock", &self.file.display().to_string()))
            }
        }
    }

    /// `#readOwner` (`src/lock.mjs:76-86`): absent = `None`; ANY read or
    /// parse failure = an UNREADABLE lock (fail-safe, never "no lock here").
    fn read_owner(&self) -> Result<Option<OwnerStamp>, CheckpointError> {
        let opened;
        let authority = if let Some(authority) = &self.authority {
            authority
        } else {
            opened = PlatformRootedDir::open(&self.root)?;
            &opened
        };
        match authority.read_file_bounded(LOCK_FILE, STAMP_BUDGET) {
            Ok(None) => Ok(None),
            Ok(Some(bytes)) => Ok(Some(parse_stamp(&bytes))),
            // An unstattable/unreadable lock routes to the held/grace paths,
            // never to a reclaim-by-default.
            Err(_) => Ok(Some(OwnerStamp {
                pid: None,
                host: None,
                started_at: None,
                pid_start: None,
                pid_ns: None,
                boot_id: None,
                unreadable: true,
            })),
        }
    }

    /// `#ageMs` (`src/lock.mjs:56-66`): mtime age of the lock file, or None
    /// when it cannot be stated — None refuses rather than reclaiming.
    fn unreadable_age_ms(&self, judged: Option<&checkpoint_fs::RemovalWitness>) -> Option<u64> {
        if self.authority.is_some() {
            // An unreadable authority-bound lock is never reclaimed from
            // ambient metadata; fail closed instead of crossing roots.
            return None;
        }
        // Age comes from the SAME pinned inode the reclaim will remove, not
        // from a by-name stat that could describe a replacement lock.
        let modified_ms = judged?.modified_ms();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs_f64()
            * 1000.0;
        (now_ms >= modified_ms).then_some((now_ms - modified_ms) as u64)
    }

    fn remove_lock_file(&mut self) -> Result<(), CheckpointError> {
        if let Some(authority) = &self.authority {
            authority.revalidate_binding()?;
            let Some(witness) = self.lock_witness.take() else {
                let Some(witness) = authority.witness_regular_file(LOCK_FILE)? else {
                    return Ok(());
                };
                let owner = parse_stamp(&witness.read_bounded(STAMP_BUDGET.bytes)?);
                if owner.unreadable
                    || owner.host.as_deref() != Some(self.host.as_str())
                    || !owner_provably_dead(&owner)
                {
                    return Err(refusal(
                        "lock/held",
                        "the authority-bound GC lock is not safely reclaimable",
                        JsonObject::from([(
                            "file",
                            JsonValue::from(self.file.display().to_string()),
                        )]),
                    ));
                }
                self.lock_witness = Some(witness);
                return self.remove_lock_file();
            };
            authority.ensure_dir_all("tmp")?;
            let transition = format!(
                "tmp/{}",
                try_staging_name(default_source().as_ref(), "lock-release")?
            );
            let _guard = take_guard(authority, self.guard_wait())?;
            let staged = authority
                .stage_witnessed_removal(LOCK_FILE, &transition, &witness)?
                .ok_or_else(|| {
                    refusal(
                        "lock/held",
                        "the witnessed GC lock vanished before release",
                        JsonObject::new(),
                    )
                })?;
            authority.finish_staged_removal(&staged)?;
            // Retain the zero-byte transition as truthful release evidence.
            // Re-resolving this attacker-visible temporary name for cleanup
            // could delete a replacement entry rather than the witnessed
            // lock inode.
            return Ok(());
        }
        // The plain path removes through `release` / `reclaim_judged`, both
        // witness-bound. There is deliberately NO unlink-by-name fallback:
        // reaching here without an authority is a custody bug, so refuse.
        Err(refusal(
            "lock/custody-uncertain",
            "refusing to remove the lock by name: no witnessed custody of the file",
            JsonObject::from([("file", JsonValue::from(self.file.display().to_string()))]),
        ))
    }
}

enum ClaimOutcome {
    Acquired(Option<checkpoint_fs::RemovalWitness>),
    Held,
}

/// Run `fn` under the store lock, releasing whatever happens
/// (`withLock`, `src/lock.mjs:207-215`). The closure receives the held lock
/// (for its notices); an inner refusal still releases before propagating.
pub fn with_lock<T>(
    root: &Path,
    command: &str,
    f: impl FnOnce(&StoreLock) -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    with_lock_waiting(root, command, lock_wait(), f)
}

/// [`with_lock`] with an explicit wait policy (see
/// [`StoreLock::acquire_waiting`]).
pub fn with_lock_waiting<T>(
    root: &Path,
    command: &str,
    wait: Option<Duration>,
    f: impl FnOnce(&StoreLock) -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    let mut lock = StoreLock::new(root)?;
    lock.acquire_waiting(command, wait)?;
    let outcome = f(&lock);
    let release = lock.release();
    // A release failure must not mask the work's own outcome, but must not
    // vanish either: surface it only when the work succeeded (the JS finally
    // lets the release rejection replace the result; we keep the louder of
    // the two and report the release failure when there is no work error).
    match (outcome, release) {
        (work, Ok(_)) => work,
        (Ok(_), Err(release)) => Err(release),
        (Err(work), Err(_)) => Err(work),
    }
}

pub(crate) fn with_lock_on_authority<T>(
    root: &Path,
    authority: &PlatformRootedDir,
    command: &str,
    f: impl FnOnce(&StoreLock) -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    let mut lock = StoreLock::new_on_authority(root, authority)?;
    lock.acquire_waiting(command, lock_wait())?;
    let outcome = f(&lock);
    let release = lock.release();
    match (outcome, release) {
        (work, Ok(_)) => work,
        (Ok(_), Err(release)) => Err(release),
        (Err(work), Err(_)) => Err(work),
    }
}

/// `base` with a sleep length drawn uniformly from its upper half: waiters
/// that started together spread out instead of colliding again. Entropy is
/// the clock's sub-microsecond noise mixed with the pid; this is a spacing
/// device, not a secret.
fn jittered(base: Duration) -> Duration {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let mut x = nanos
        ^ u64::from(std::process::id()).rotate_left(32)
        ^ SEQ
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    let half = base / 2;
    half + half.mul_f64((x % 1000) as f64 / 1000.0)
}

/// The refusal for a lock still held when the wait ran out. The human line is
/// one plain sentence naming the holder; the detail carries what a script
/// needs (`--json`).
fn lock_timeout(busy: &CheckpointError, waited: Duration, limit: Duration) -> CheckpointError {
    let owner = busy.detail.get("owner").cloned();
    let known = owner.as_ref().and_then(JsonValue::as_object).and_then(|o| {
        let pid = o.get("pid").and_then(JsonValue::as_int)?;
        let host = o.get("host").and_then(JsonValue::as_str)?;
        Some(format!("pid {pid} on {host}"))
    });
    let guard_busy = busy.detail.get("reason").and_then(JsonValue::as_str) == Some("guard-busy");
    // `who still holds its lock`: the lock's holder when the file names one;
    // a process busy changing the lock when it was the guard that was held
    // (its pid is not recorded anywhere); otherwise an unreadable file.
    let holder = if guard_busy {
        "another process is changing the store lock".to_string()
    } else {
        format!(
            "{} still holds its lock",
            known.unwrap_or_else(|| "a lock file that cannot be read".to_string())
        )
    };
    let mut detail = JsonObject::new();
    if let Some(owner) = owner {
        detail.set("owner", owner);
    }
    if let Some(reason) = busy.detail.get("reason") {
        detail.set("reason", reason.clone());
    }
    detail.set("waited_ms", JsonValue::Int(waited.as_millis() as i64));
    detail.set("timeout_ms", JsonValue::Int(limit.as_millis() as i64));
    detail.set("retryable", JsonValue::Bool(true));
    let waited_for = if limit.is_zero() {
        String::new()
    } else if limit < Duration::from_secs(1) {
        format!(" after {} ms", limit.as_millis())
    } else {
        // The value as given: `--lock-timeout 1.5` says 1.5, not 2.
        format!(" after {} s", limit.as_secs_f64())
    };
    refusal(
        "lock/timeout",
        format!(
            "the store is busy: {holder}{waited_for}, so nothing was changed and the command \
             can simply be run again"
        ),
        detail,
    )
}

/// This host's identity (module doc §platform divergences).
fn host_name() -> Result<String, CheckpointError> {
    fn unavailable() -> CheckpointError {
        refusal(
            "lock/host-unavailable",
            "this platform cannot report a trustworthy hostname; refusing to guess a \
             lock-owner identity",
            JsonObject::from([(
                "recover",
                JsonValue::from("supply the host explicitly via the lock options"),
            )]),
        )
    }
    #[cfg(target_os = "linux")]
    {
        let read = |path: &str| -> Option<String> {
            std::fs::read_to_string(path)
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
        };
        read("/proc/sys/kernel/hostname")
            .or_else(|| read("/etc/hostname"))
            .ok_or_else(unavailable)
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .filter(|name| !name.is_empty())
            .ok_or_else(unavailable)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Err(unavailable())
    }
}

/// What the OS says about a pid on this host.
enum Probe {
    /// No such process.
    Absent,
    /// A process, with its start time when the platform reports one.
    Present(Option<String>),
    /// The probe itself failed: say nothing (callers treat it as alive).
    /// (The Windows probe cannot tell this apart and never builds it.)
    #[cfg_attr(windows, allow(dead_code))]
    Unknown,
}

fn probe_process(pid: i64) -> Probe {
    if pid <= 0 {
        return Probe::Absent;
    }
    #[cfg(target_os = "linux")]
    {
        Procfs::real().probe(pid)
    }
    #[cfg(windows)]
    {
        // OpenProcess + GetProcessTimes through the fs crate's scoped-unsafe
        // Windows module: no child process, no PATH, no execution policy,
        // no locale. A pid that does not fit a u32 cannot be a Windows pid.
        let Ok(pid) = u32::try_from(pid) else {
            return Probe::Absent;
        };
        match checkpoint_fs::windows_process_probe(pid) {
            checkpoint_fs::ProcessProbe::Absent => Probe::Absent,
            checkpoint_fs::ProcessProbe::Present(start) => Probe::Present(start),
            checkpoint_fs::ProcessProbe::Unknown => Probe::Unknown,
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        // `ps -o lstart=` prints the start time to the SECOND, so a pid
        // reused within the same second as its former holder's start is not
        // told apart (a one-second blind spot, far narrower than none), and
        // its format follows the locale unless forced: LC_ALL=C pins it. Any
        // output that is not that shape is an unknown start time ("alive,
        // never stale"), never a mismatch.
        match std::process::Command::new("ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .output()
        {
            Err(_) => Probe::Unknown,
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if output.status.success() && !text.is_empty() {
                    Probe::Present(valid_lstart(&text).then_some(text))
                } else if output.status.code() == Some(1) {
                    Probe::Absent
                } else {
                    Probe::Unknown
                }
            }
        }
    }
}

/// Is `text` a C-locale `ps -o lstart=` value, `Www Mmm dd hh:mm:ss yyyy`?
/// Anything else (a localised or reformatted line) is not trusted as a start
/// time. Used by the non-Linux unix probe; checked on every platform.
#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
fn valid_lstart(text: &str) -> bool {
    let fields: Vec<&str> = text.split_whitespace().collect();
    let [weekday, month, day, clock, year] = fields[..] else {
        return false;
    };
    let alpha3 = |s: &str| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic());
    let digits = |s: &str, n: std::ops::RangeInclusive<usize>| {
        n.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
    };
    let clock_ok = clock.split(':').count() == 3 && clock.split(':').all(|p| digits(p, 2..=2));
    alpha3(weekday) && alpha3(month) && digits(day, 1..=2) && clock_ok && digits(year, 4..=4)
}

/// This process's PID namespace, where the platform has them.
fn pid_namespace() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        Procfs::real().namespace()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// This boot's id (Linux), or `None`.
fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        Procfs::real().boot_id()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The Linux `/proc` as a value, so that every judgement made from it can be
/// tested against a fake root (the root is injected, never a verdict).
#[cfg(target_os = "linux")]
struct Procfs {
    root: PathBuf,
}

#[cfg(target_os = "linux")]
impl Procfs {
    fn real() -> Procfs {
        Procfs {
            root: PathBuf::from("/proc"),
        }
    }

    fn read(&self, rel: &[&str]) -> Option<String> {
        let path = rel
            .iter()
            .fold(self.root.clone(), |path, part| path.join(part));
        std::fs::read_to_string(path).ok()
    }

    /// Can this process read its OWN entry? If not, `/proc` is missing or is
    /// not this process's view (a chroot or sandbox without it), and "no such
    /// pid" means nothing.
    fn sees_itself(&self) -> bool {
        self.read(&["self", "stat"]).is_some()
    }

    /// Is `/proc` mounted with `hidepid`? Then another user's live process
    /// looks absent. `None`: cannot tell (no mount line to read).
    fn hides_other_processes(&self) -> Option<bool> {
        let mountinfo = self.read(&["self", "mountinfo"])?;
        let mut hidden = None;
        for line in mountinfo.lines() {
            let Some((before, after)) = line.split_once(" - ") else {
                continue;
            };
            let before: Vec<&str> = before.split_whitespace().collect();
            let after: Vec<&str> = after.split_whitespace().collect();
            if before.get(4) != Some(&"/proc") || after.first() != Some(&"proc") {
                continue;
            }
            let options = format!(
                "{},{}",
                before.get(5).copied().unwrap_or(""),
                after.get(2).copied().unwrap_or("")
            );
            hidden = Some(options.split(',').any(|option| {
                option
                    .strip_prefix("hidepid=")
                    .is_some_and(|value| !matches!(value, "0" | "off"))
            }));
        }
        hidden
    }

    fn namespace(&self) -> Option<String> {
        std::fs::read_link(self.root.join("self").join("ns").join("pid"))
            .ok()
            .map(|link| link.to_string_lossy().into_owned())
    }

    /// Is this process in the host's initial PID namespace? `NSpid` in
    /// `/proc/self/status` lists one pid per namespace level; one entry means
    /// there is no outer namespace. `None`: not stated (old kernel).
    fn in_initial_namespace(&self) -> Option<bool> {
        let status = self.read(&["self", "status"])?;
        let line = status.lines().find(|l| l.starts_with("NSpid:"))?;
        Some(line.split_whitespace().skip(1).count() == 1)
    }

    fn boot_id(&self) -> Option<String> {
        self.read(&["sys", "kernel", "random", "boot_id"])
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    /// `Absent` needs positive proof: our own entry is readable, `/proc` is
    /// not hiding other users' processes, and this pid's entry is missing.
    /// Anything else that goes wrong is `Unknown`.
    fn probe(&self, pid: i64) -> Probe {
        match std::fs::read_to_string(self.root.join(pid.to_string()).join("stat")) {
            // Field 22 (starttime, clock ticks since boot). The command name
            // is field 2 and may hold spaces and parentheses, so count from
            // the LAST ')': fields 3.. follow it.
            Ok(text) => Probe::Present(
                text.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(19))
                    .map(str::to_string),
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.sees_itself() && self.hides_other_processes() == Some(false) {
                    Probe::Absent
                } else {
                    Probe::Unknown
                }
            }
            Err(_) => Probe::Unknown,
        }
    }
}

/// The stamp as written: the four canonical fields plus, when this platform
/// can state them, the process start time and PID namespace that make the
/// pid unambiguous.
fn stamp_payload(stamp: &LockStamp) -> Result<Vec<u8>, CheckpointError> {
    let mut object = JsonObject::from([
        ("command", JsonValue::from(stamp.command.as_str())),
        ("host", JsonValue::from(stamp.host.as_str())),
        ("pid", JsonValue::Int(stamp.pid)),
        ("started_at", JsonValue::from(stamp.started_at.as_str())),
    ]);
    if let Probe::Present(Some(start)) = probe_process(stamp.pid) {
        object.set("pid_start", JsonValue::from(start));
    }
    if let Some(namespace) = pid_namespace() {
        object.set("pid_ns", JsonValue::from(namespace));
    }
    if let Some(boot) = boot_id() {
        object.set("boot_id", JsonValue::from(boot));
    }
    canonical_bytes(&JsonValue::Object(object))
}

/// Is the same-host `owner` PROVABLY dead? Only then may its lock be taken
/// over; "dead" needs positive proof and every doubt answers `false` (never
/// steal a maybe-live lock). On Linux it is proven by either of:
/// - a different BOOT: the stamp's `boot_id` differs from this boot's, so
///   every process of the stamp's boot is gone (the one case where "different"
///   proves death; the caller has already matched the host);
/// - the pid's `/proc` entry missing, where that means something: our own
///   entry is readable, `/proc` hides nothing (`hidepid`), this process's PID
///   namespace is known and the stamp's is the same (or the stamp predates
///   namespaces and we are in the host's initial namespace), so the stamp's
///   pid is a pid of THIS `/proc`; or a live pid whose start time differs from
///   the recorded one (a reused pid).
///
/// A pid from another namespace, a missing or hidden `/proc`, an unknown
/// namespace, or a failed probe is alive. With no start time recorded (older
/// stamps) a live pid is taken to be the owner.
#[cfg(target_os = "linux")]
fn owner_provably_dead(owner: &OwnerStamp) -> bool {
    owner_provably_dead_in(&Procfs::real(), owner)
}

#[cfg(target_os = "linux")]
fn owner_provably_dead_in(proc: &Procfs, owner: &OwnerStamp) -> bool {
    let Some(pid) = owner.pid else {
        return true;
    };
    if let (Some(theirs), Some(ours)) = (&owner.boot_id, proc.boot_id()) {
        if *theirs != ours {
            return true;
        }
    }
    match (&owner.pid_ns, proc.namespace()) {
        (Some(theirs), Some(ours)) if *theirs == ours => {}
        // Another namespace, or ours unknown: this /proc cannot speak for it.
        (Some(_), _) => return false,
        // A stamp from before namespaces were recorded: only the host's own
        // (initial) namespace can be assumed to be where it was written.
        (None, _) => {
            if proc.in_initial_namespace() != Some(true) {
                return false;
            }
        }
    }
    match proc.probe(pid) {
        Probe::Absent => true,
        Probe::Unknown => false,
        Probe::Present(now) => match (&owner.pid_start, now) {
            (Some(recorded), Some(now)) => *recorded != now,
            _ => false,
        },
    }
}

#[cfg(not(target_os = "linux"))]
fn owner_provably_dead(owner: &OwnerStamp) -> bool {
    let Some(pid) = owner.pid else {
        return true;
    };
    match probe_process(pid) {
        Probe::Absent => true,
        Probe::Unknown => false,
        Probe::Present(now) => match (&owner.pid_start, now) {
            (Some(recorded), Some(now)) => *recorded != now,
            _ => false,
        },
    }
}

/// Directory fsync after the claim: real on POSIX, honest no-op on Windows
/// (the same posture the fs backend pins for `sync_dir`).
fn sync_root_dir(root: &Path) -> Result<(), CheckpointError> {
    #[cfg(unix)]
    {
        std::fs::File::open(root)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| io_err(e, "sync store root dir", &root.display().to_string()))
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        Ok(())
    }
}

/// Parse a stored stamp leniently; ANY failure is the unreadable owner
/// (`src/lock.mjs:84`).
fn parse_stamp(bytes: &[u8]) -> OwnerStamp {
    let mut owner = OwnerStamp {
        pid: None,
        host: None,
        started_at: None,
        pid_start: None,
        pid_ns: None,
        boot_id: None,
        unreadable: true,
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return owner;
    };
    let Ok(parsed) = parse_json(text) else {
        return owner;
    };
    let Some(object) = parsed.as_object() else {
        return owner;
    };
    owner.pid = object.get("pid").and_then(JsonValue::as_int);
    owner.host = object
        .get("host")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.started_at = object
        .get("started_at")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.pid_start = object
        .get("pid_start")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.pid_ns = object
        .get("pid_ns")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.boot_id = object
        .get("boot_id")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.unreadable = false;
    owner
}

/// The owner row as notice/refusal detail (`detail.owner`).
fn stamp_value(owner: &OwnerStamp) -> JsonValue {
    if owner.unreadable {
        return JsonValue::Object(JsonObject::from([("unreadable", JsonValue::Bool(true))]));
    }
    JsonValue::Object(JsonObject::from([
        (
            "pid",
            owner.pid.map(JsonValue::Int).unwrap_or(JsonValue::Null),
        ),
        (
            "host",
            owner
                .host
                .as_deref()
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null),
        ),
        (
            "started_at",
            owner
                .started_at
                .as_deref()
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null),
        ),
    ]))
}

fn lock_held(
    message: impl Into<String>,
    detail: impl IntoIterator<Item = (&'static str, JsonValue)>,
) -> CheckpointError {
    refusal(
        "lock/held",
        message,
        detail
            .into_iter()
            .fold(JsonObject::new(), |mut object, (key, value)| {
                object.set(key, value);
                object
            }),
    )
}

/// The test-only PAUSE seam, port of `src/pause-points.mjs` (module doc
/// §seams). Inert unless BOTH env gates are set; waits for the release FILE,
/// loudly timing out rather than handing back unverified results.
///
/// NOTE for the conductor: the exhaustive pause-point list lives HERE until
/// registered alongside `crate::seam::CRASH_POINTS` (whose unknown-name law
/// this mirrors deliberately).
pub fn pause_point(name: &str) {
    if !PAUSE_POINTS.contains(&name) {
        panic!("unknown pause point {name}; add it to PAUSE_POINTS or fix the caller");
    }
    if std::env::var(ENV_PAUSE_ALLOW).as_deref() != Ok("1") {
        return;
    }
    let Ok(target) = std::env::var(ENV_PAUSE_AT) else {
        return;
    };
    if target != name {
        return;
    }
    let Ok(release) = std::env::var(ENV_PAUSE_RELEASE) else {
        panic!("pause point {name} is armed but {ENV_PAUSE_RELEASE} is unset; refusing to block with no way to be released");
    };
    // Announce arrival so a driver can order its half without guessing sleeps
    // (one hand-rolled JSON row; no dependency is warranted here).
    if let Ok(signal) = std::env::var(ENV_PAUSE_SIGNAL) {
        let _ = std::fs::write(
            signal,
            format!(
                "{{\"event\":\"pause-point-engaged\",\"point\":\"{name}\",\"pid\":{}}}\n",
                std::process::id()
            ),
        );
    }
    let timeout = Duration::from_secs(30);
    let poll = Duration::from_millis(5);
    let started = std::time::Instant::now();
    while !Path::new(&release).exists() {
        if started.elapsed() >= timeout {
            panic!(
                "pause point {name} waited {}ms for {release} and was never released",
                timeout.as_millis()
            );
        }
        std::thread::sleep(poll);
    }
}

#[cfg(test)]
#[path = "lock/tests.rs"]
mod tests;
