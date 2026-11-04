//! Per-thread wait policy and bounded contention retries.

use super::StoreLock;
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use std::cell::Cell;
use std::time::{Duration, Instant};

thread_local! {
    /// The calling thread's lock-wait policy; see [`set_lock_wait`].
    static LOCK_WAIT: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// First and largest pause between two claim attempts of a waiting acquire.
const BACKOFF_START: Duration = Duration::from_millis(10);
const BACKOFF_CAP: Duration = Duration::from_millis(500);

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

impl StoreLock {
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
