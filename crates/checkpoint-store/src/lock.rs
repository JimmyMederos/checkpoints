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
//! lock you no longer own (the `lock-release-steals` mutant law). There is
//! NO reentrancy: a second `acquire` in the same process sees its own LIVE
//! pid and refuses `lock/held` / `process-alive`, exactly like the JS
//! `lawEveryMutatingVerbTakesTheStoreLock` gate demands ("no re-entrancy
//! exemption, and there must not be").
//!
//! Bootstrap contention retry (JS `store.mjs:1410-1440`) lives at its call
//! site in [`crate::init`]: bounded wait (5 s), retry ONLY `lock/held`,
//! 25 ms backoff, config RE-READ between attempts.
//!
//! # Platform divergences (classified)
//!
//! - **link/remove**: checkpoint-fs exposes no hard-link or unlink
//!   primitive on its rooted authority (fs lane scope), so the CLAIM and
//!   RELEASE effects run through cross-platform `std::fs::hard_link` /
//!   `std::fs::remove_file` on paths INSIDE the witnessed store root,
//!   while staging, reading, and metadata stay on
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

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// Pause-point vocabulary declared by THIS module until the conductor
/// registers the names in the seam lists (see the module doc).
pub const PAUSE_POINTS: &[&str] = &["open-store:pre-lock-read"];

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
    notices: Vec<LockNotice>,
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
            notices: Vec::new(),
        })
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
        std::fs::create_dir_all(&self.root)
            .map_err(|e| io_err(e, "ensure store root", &self.root.display().to_string()))?;

        let stamp = LockStamp {
            pid: i64::from(std::process::id()),
            host: self.host.clone(),
            command: command.to_string(),
            started_at: crate::init::iso_ms_utc((self.now_epoch_ms)() as i64),
        };
        let payload = stamp.canonical_bytes()?;

        for _attempt in 0..2 {
            match self.claim(&payload)? {
                ClaimOutcome::Acquired => {
                    self.held = true;
                    self.stamp = Some(stamp);
                    return Ok(());
                }
                ClaimOutcome::Held => {}
            }

            let owner = self.read_owner()?;
            let Some(owner) = owner else {
                continue; // vanished between the two calls; retry once (lock.mjs:131)
            };

            if owner.unreadable {
                // AN UNREADABLE LOCK MUST NOT BRICK THE STORE FOREVER
                // (lock.mjs:133-160): refused while fresh, reclaimed loudly
                // past the grace window.
                let age = self.unreadable_age_ms();
                if age.is_some_and(|age| age as u128 >= self.unreadable_grace.as_millis()) {
                    let age_ms = age.unwrap_or_default();
                    self.notices.push(LockNotice {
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
                    });
                    self.remove_lock_file()?;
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
            let alive = !foreign && owner.pid.is_some_and(process_alive);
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
            self.notices.push(LockNotice {
                kind: "stale-lock-reclaimed",
                detail: JsonObject::from([
                    ("owner", stamp_value(&owner)),
                    (
                        "at",
                        JsonValue::from(crate::init::iso_ms_utc((self.now_epoch_ms)() as i64)),
                    ),
                ]),
            });
            self.remove_lock_file()?;
        }

        Err(refusal(
            "lock/contended",
            "could not acquire the store lock",
            JsonObject::from([("file", JsonValue::from(self.file.display().to_string()))]),
        ))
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
            self.notices.push(LockNotice {
                kind: "lock-not-ours-at-release",
                detail: JsonObject::from([
                    (
                        "owner",
                        match &owner {
                            Some(o) => stamp_value(o),
                            None => JsonValue::Null, // vanished; nothing to name
                        },
                    ),
                    (
                        "held",
                        own.as_ref()
                            .and_then(|stamp| {
                                stamp
                                    .canonical_bytes()
                                    .ok()
                                    .and_then(|bytes| parse_json_bytes(&bytes).ok())
                            })
                            .unwrap_or(JsonValue::Null),
                    ),
                    (
                        "at",
                        JsonValue::from(crate::init::iso_ms_utc((self.now_epoch_ms)() as i64)),
                    ),
                ]),
            });
            return Ok(false);
        }
        self.remove_lock_file()?;
        Ok(true)
    }

    // -- acquire internals ---------------------------------------------------

    /// One claim attempt: stage → link → dir-fsync → sweep
    /// (`src/lock.mjs:98-128`).
    fn claim(&mut self, payload: &[u8]) -> Result<ClaimOutcome, CheckpointError> {
        // Staging rides the platform-selected rooted authority: exclusive
        // wx create under tmp/ + file fsync through the pinned handles.
        let authority = PlatformRootedDir::open(&self.root)?;
        let staging = try_staging_name(default_source().as_ref(), "lock")?;
        let staged =
            authority.stage_named_publication("tmp", &staging, payload, PublishOptions::DURABLE)?;

        // THE ATOMIC CLAIM: link(staging → lock.json). EEXIST = held. The
        // fs lane exposes no hard-link primitive yet (see module doc), so
        // the effect runs through std on paths inside the witnessed root —
        // the source name was minted and fsynced THROUGH the authority.
        let staging_path = self.root.join("tmp").join(staged.staging_name());
        let claimed = std::fs::hard_link(&staging_path, &self.file);
        match claimed {
            Ok(()) => {
                // fsync the store-root dir while the new dirent exists
                // (JS syncDir before the staging sweep).
                sync_root_dir(&self.root)?;
                staged.discard(); // sweep staging THROUGH the pinned tmp handle
                Ok(ClaimOutcome::Acquired)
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
        let authority = PlatformRootedDir::open(&self.root)?;
        match authority.read_file_bounded(LOCK_FILE, STAMP_BUDGET) {
            Ok(None) => Ok(None),
            Ok(Some(bytes)) => Ok(Some(parse_stamp(&bytes))),
            // An unstattable/unreadable lock routes to the held/grace paths,
            // never to a reclaim-by-default.
            Err(_) => Ok(Some(OwnerStamp {
                pid: None,
                host: None,
                started_at: None,
                unreadable: true,
            })),
        }
    }

    /// `#ageMs` (`src/lock.mjs:56-66`): mtime age of the lock file, or None
    /// when it cannot be stated — None refuses rather than reclaiming.
    fn unreadable_age_ms(&self) -> Option<u64> {
        let modified = std::fs::metadata(&self.file).ok()?.modified().ok()?;
        let age = std::time::SystemTime::now().duration_since(modified).ok()?;
        Some(age.as_millis() as u64)
    }

    fn remove_lock_file(&self) -> Result<(), CheckpointError> {
        // Removes the NAME (win32: unlink-as-a-link semantics via std).
        if let Err(e) = std::fs::remove_file(&self.file) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(io_err(e, "remove lock", &self.file.display().to_string()));
            }
        }
        Ok(())
    }
}

enum ClaimOutcome {
    Acquired,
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
    let mut lock = StoreLock::new(root)?;
    lock.acquire(command)?;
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

/// Is `pid` a LIVE process ON THIS HOST? Fail-safe: an unanswerable probe
/// classifies as ALIVE (refuse the caller, never steal a maybe-live lock).
fn process_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        // /proc/<pid> existence is the Linux-honest kill(pid,0)-class
        // answer available without libc (module doc §divergences).
        std::fs::symlink_metadata(format!("/proc/{pid}")).is_ok()
    }
    #[cfg(windows)]
    {
        probe_by_command(
            "tasklist",
            &["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"],
            &pid.to_string(),
        )
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        probe_by_command("ps", &["-p", &pid.to_string()], &pid.to_string())
    }
}

/// Spawn-probe fallback for platforms without /proc: the pid must appear in
/// the listing. Probe failure classifies ALIVE (fail-safe).
#[cfg(any(windows, not(target_os = "linux")))]
fn probe_by_command(program: &str, args: &[&str], needle: &str) -> bool {
    let Ok(output) = std::process::Command::new(program).args(args).output() else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        // Word-boundary containment: "PID eq 123" listings embed the pid
        // as a delimited field, never as a substring of another number.
        line.split(|c: char| !(c.is_alphanumeric() || c == '"'))
            .any(|field| field == needle)
    })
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
mod tests {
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
}
