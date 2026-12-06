//! The cross-platform per-store single-writer lock.
//!
//! The lock SERIALIZES COMMANDS ONLY: it makes no claim
//! that the world stands still while work runs. Reads stay lock-free.
//!
//! # Protocol
//!
//! Stamp `{pid, host, command, started_at}` serialized as CANONICAL JSON
//! (checkpoint-format). The field set is the lock's wire shape; the byte
//! order is the canonical sorted form everything else here speaks.
//!
//! Acquire (`StoreLock::acquire`, ≤2 attempts):
//!
//! 1. stage the stamp under `<root>/tmp/` — exclusive create (`wx`) + file
//!    fsync THROUGH the rooted authority
//!    ([`PlatformRootedDir::stage_named_publication`] →
//!    `create_staging`/`sync_all`);
//! 2. **`link(staging → <root>/lock.json)`** is the atomic claim: `EEXIST`
//!    means held. Never an O_EXCL shortcut, never a create-then-fill — the
//!    lock file is never observably empty;
//! 3. fsync the store-root directory (POSIX; honest no-op on Windows);
//! 4. sweep the staging file through the pinned tmp handle.
//!
//! Contention on EEXIST, in this order:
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
//! pid and refuses `lock/held` / `process-alive` ("no re-entrancy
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
//! Bootstrap contention retry lives at its call
//! site in [`crate::init`]: bounded wait (5 s), retry ONLY `lock/held`,
//! 25 ms backoff, config RE-READ between attempts.
//!
//! # Platform notes
//!
//! - **link/remove**: checkpoint-fs exposes no hard-link primitive on its
//!   rooted authority (fs lane scope), so the CLAIM effect runs through
//!   cross-platform `std::fs::hard_link` on paths INSIDE the witnessed
//!   store root (RELEASE and RECLAIM are witnessed renames through the
//!   rooted authority, never unlink-by-name), while staging, reading, and
//!   metadata stay on
//!   [`PlatformRootedDir`]. `hard_link` is CreateHardLinkW on Windows —
//!   the standard hard-link primitive there.
//! - **hostname**: linux reads `/proc/sys/kernel/hostname` (fallback
//!   `/etc/hostname`); Windows reads `COMPUTERNAME` (documented honesty
//!   gap: an environment variable, not a syscall — std offers no stable
//!   gethostname); other unix (macOS) asks the kernel, `uname(2)` through
//!   `checkpoint_fs::process::host_node_name` (a macOS node name can change
//!   with the network: the old stamp then reads as another host's, which is
//!   refused, never stolen); any failure is the typed refusal
//!   `lock/host-unavailable` rather than a guessed identity.
//! - **pid liveness** (`process_alive`, the unix `kill(pid,0)`-class):
//!   - *linux*: `/proc/<pid>` existence via std — Linux-honest. Divergence
//!     from `kill(pid,0)`: EPERM cannot be distinguished (a hidepid=2
//!     procfs would HIDE a foreign-user process and misread it dead), and
//!     zombies read as alive. Both err toward "alive" = never steal, the
//!     safe direction.
//!   - *windows*: `checkpoint_fs::windows_process_probe` (`OpenProcess`,
//!     `GetExitCodeProcess`, `GetProcessTimes`; the one unsafe module lives in
//!     checkpoint-fs); a probe FAILURE is classified ALIVE (fail-safe:
//!     refuse, never steal).
//!   - *other unix*: `kill(pid, 0)` without a signal
//!     (`checkpoint_fs::process::pid_probe`): only ESRCH is absent, EPERM is
//!     alive, any other answer is a failed probe (alive). No start time is
//!     recorded, so a reused pid holds the lock until it exits.
//! - **dir fsync**: POSIX-real on unix; Windows skips it (there is no
//!   directory fsync — the same honest `Ok(false)` the fs backend pins).
//!
//! # Seams
//!
//! The exhaustive-list law lives in `crate::seam` (crash points) — NOT
//! here; this module declares its own pause-point vocabulary:
//!
//! - `open-store:pre-lock-read` — fired by [`pause_point`] just before init's
//!   bootstrap lock window. Armed only by
//!   BOTH `CHECKPOINT_ALLOW_PAUSE_POINTS=1` and `CHECKPOINT_PAUSE_AT=<name>`,
//!   released by the `CHECKPOINT_PAUSE_RELEASE` file, announced through
//!   `CHECKPOINT_PAUSE_SIGNAL`, bounded-wait, loud timeout.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::late_warnings::{record_late_warning, LateWarning};
#[cfg(test)]
use checkpoint_format::{canonical_bytes, parse_json};
use checkpoint_format::{parse_json_bytes, CheckpointError, JsonObject, JsonValue};
#[cfg(not(target_os = "macos"))]
use checkpoint_fs::error::io as io_err;
use checkpoint_fs::{ByteBudget, PlatformRootedDir};

use crate::rand::{default_source, try_staging_name};

mod custody;
mod owner;
mod wait;
use custody::take_guard;
#[cfg(test)]
use owner::parse_stamp;
pub use owner::LockStamp;
use owner::{host_name, owner_provably_dead, stamp_payload, stamp_value, OwnerStamp};
#[cfg(all(test, target_os = "linux"))]
use owner::{owner_provably_dead_in, Procfs};
pub use wait::{lock_wait, set_lock_wait, LockWaitGuard};

/// How long an UNREADABLE lock must sit untouched before it can be reclaimed
pub const UNREADABLE_LOCK_GRACE_MS: u64 = 10_000;

/// The lock file name (`path.join(storeRoot, "lock.json")`).
pub const LOCK_FILE: &str = "lock.json";

/// Default bounded bootstrap contention wait (5 000 ms).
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

/// How long a verb waits for a busy store lock when its caller does not say:
/// the `ckpt` default (`--lock-timeout`, `CKPT_LOCK_TIMEOUT`).
pub const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(30);

/// Drain this thread's warnings about work that followed a successful verb.
pub fn take_late_warnings() -> Vec<String> {
    checkpoint_format::late_warnings::take_late_warnings()
        .into_iter()
        .map(|warning| match warning {
            LateWarning::Text(message) => message,
            LateWarning::Typed(warning) => warning.to_string(),
        })
        .collect()
}

/// Pause-point vocabulary declared by THIS module (see the module doc).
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

/// A loud fact handed back to the caller (data, never text): the notice
/// shapes `{kind, ...}`.
#[derive(Debug, Clone)]
pub struct LockNotice {
    /// `stale-lock-reclaimed` | `unreadable-lock-reclaimed` |
    /// `lock-not-ours-at-release`.
    pub kind: &'static str,
    /// The remaining fields of the notice row.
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
    #[cfg(target_os = "macos")]
    bootstrap_admitted: bool,
    gc_custody: bool,
    lock_witness: Option<checkpoint_fs::RemovalWitness>,
    /// While a waiting acquire is running: when its budget ends. A guard
    /// wait is capped at what is left of it.
    deadline: Option<Instant>,
}

impl StoreLock {
    /// A lock over the store rooted at `root`, stamped with THIS process's
    /// pid and THIS host's identity. The root directory itself must
    /// exist or be
    /// creatable; [`Self::acquire`] ensures it.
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
            #[cfg(target_os = "macos")]
            bootstrap_admitted: false,
            gc_custody: false,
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
        lock.gc_custody = true;
        Ok(lock)
    }

    fn open_root(&self) -> Result<PlatformRootedDir, CheckpointError> {
        match &self.authority {
            Some(authority) => authority.try_clone(),
            None => PlatformRootedDir::open(&self.root),
        }
    }

    /// Override the local host identity so tests can deterministically
    /// simulate foreign holders by writing stamps for other hosts.
    #[cfg(test)]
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
    #[cfg(test)]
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

    /// Acquire the lock for `command`. At most two
    /// claim attempts; every reclaim is recorded as a notice datum.
    pub fn acquire(&mut self, command: &str) -> Result<(), CheckpointError> {
        // Ensure the store root itself.
        #[cfg(not(target_os = "macos"))]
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
                continue; // vanished between the two calls; retry once
            };

            if owner.unreadable {
                // AN UNREADABLE LOCK MUST NOT BRICK THE STORE FOREVER
                // refused while fresh, reclaimed loudly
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

            // DEAD LOCAL PID → stale reclaim, loudly.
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

    /// Release ONLY a lock we still own: the file is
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
        if self.gc_custody {
            self.remove_lock_file()?;
            return Ok(true);
        }
        // RELEASE: the name-level comparison above is only a pre-check —
        // between it and an unlink-by-name a slower contender (which judged
        // the previous lock stale) can swap in its own fresh lock, and a
        // by-name unlink would delete THAT holder's lock (two holders). So
        // removal is bound to the inode witnessed at claim time: its bytes
        // must still be our stamp, and the rename into the removal
        // transition re-checks that the name still denotes that same inode.
        let authority = self.open_root()?;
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
        record_late_warning(LateWarning::Text(message));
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
}

enum ClaimOutcome {
    Acquired(Option<checkpoint_fs::RemovalWitness>),
    Held,
}

/// Run `fn` under the store lock, releasing whatever happens
/// The closure receives the held lock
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
    with_prepared_lock(StoreLock::new(root)?, command, wait, f)
}

pub(crate) fn with_bootstrap_lock<T>(
    root: &Path,
    f: impl FnOnce(&StoreLock) -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    let lock = StoreLock::new(root)?;
    #[cfg(target_os = "macos")]
    let lock = StoreLock {
        bootstrap_admitted: true,
        ..lock
    };
    with_prepared_lock(lock, "open-store", None, f)
}

pub(crate) fn with_history_lock<T>(
    root: &Path,
    authority: &PlatformRootedDir,
    command: &str,
    f: impl FnOnce(&StoreLock) -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    let mut lock = StoreLock::new(root)?;
    lock.authority = Some(authority.try_clone()?);
    with_prepared_lock(lock, command, lock_wait(), f)
}

fn with_prepared_lock<T>(
    mut lock: StoreLock,
    command: &str,
    wait: Option<Duration>,
    f: impl FnOnce(&StoreLock) -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    lock.acquire_waiting(command, wait)?;
    // Every save and head change holds the store lock while it works: the
    // window in which a restore that starts now must be kept out by the
    // restore guard that command holds (HAZARDS R8).
    crate::seam::pause_point("store:lock-held-before-work");
    let outcome = f(&lock);
    let release = lock.release();
    // A release failure must not mask the work's own outcome, but must not
    // vanish either: surface it only when the work succeeded (we keep the louder of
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

/// The test-only PAUSE seam (module doc
/// §seams). Inert unless BOTH env gates are set; waits for the release FILE,
/// loudly timing out rather than handing back unverified results.
///
/// NOTE: the exhaustive pause-point list lives HERE until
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
