//! Bounded, opt-in process diagnostics for the manual broker driver only.
//!
//! Inclusive spans overlap. Exclusive time subtracts instrumented direct
//! children on the same thread, including fixture pauses. Uninstrumented work
//! remains in the enclosing span. No filesystem authority or outcome lives here.

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use checkpoint_format::{JsonObject, JsonValue};

macro_rules! metrics {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum Metric { $($variant),+ }
        const METRICS: &[(Metric, &str)] = &[$((Metric::$variant, $name)),+];
        const COUNT: usize = METRICS.len();
    };
}

metrics! {
    Command => "command",
    FixturePause => "fixture_pause",
    SessionOpen => "session_open",
    Admission => "admission",
    ArchiveCapture => "archive_capture",
    ArchiveFile => "archive_file",
    Verification => "verification",
    Apply => "apply",
    RescueCheck => "rescue_check",
    JournalRead => "journal_read",
    PlanPublish => "plan_publish",
    JournalFullPublish => "journal_full_publish",
    JournalProgressPublish => "journal_progress_publish",
    PinOpen => "pin_open",
    PinLocked => "pin_locked",
    PinClosure => "pin_closure",
    PinMembership => "pin_membership",
    LockAcquire => "lock_acquire",
    LockAcquireWaiting => "lock_acquire_waiting",
    LockRelease => "lock_release",
    BlobPublish => "blob_publish",
    BlobHash => "blob_hash",
    SourceHash => "source_hash",
    NamespaceMove => "namespace_move",
    NamespaceUnlink => "namespace_unlink",
    NamespaceRmdir => "namespace_rmdir",
    NamespaceDirectorySync => "namespace_directory_sync",
    FileSync => "file_sync",
    DirectorySync => "directory_sync",
    JournalFileSync => "journal_file_sync",
    JournalDirectorySync => "journal_directory_sync",
    BlobFileSync => "blob_file_sync",
    BlobDirectorySync => "blob_directory_sync",
    PinFileSync => "pin_file_sync",
    PinDirectorySync => "pin_directory_sync",
    LockFileSync => "lock_file_sync",
    LockDirectorySync => "lock_directory_sync",
}

const MAX_DEPTH: usize = 64;
const LIMIT: u64 = i64::MAX as u64;
static ENABLED: AtomicBool = AtomicBool::new(false);
static INCONSISTENT: AtomicBool = AtomicBool::new(false);
static TRUNCATED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static COUNTERS: [Counter; COUNT] = [const { Counter::new() }; COUNT];

struct Counter {
    count: AtomicU64,
    inclusive: AtomicU64,
    exclusive: AtomicU64,
}
impl Counter {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            inclusive: AtomicU64::new(0),
            exclusive: AtomicU64::new(0),
        }
    }
}

#[derive(Clone, Copy)]
struct Frame {
    metric: Metric,
    children: u64,
}
struct Stack {
    frames: [Frame; MAX_DEPTH],
    depth: usize,
}
thread_local! {
    static SYNC_CONTEXT: Cell<(Option<Metric>, usize)> = const { Cell::new((None, 0)) };
    static STACK: RefCell<Stack> = const { RefCell::new(Stack {
        frames: [Frame { metric: Metric::Command, children: 0 }; MAX_DEPTH],
        depth: 0,
    }) };
}

fn add(counter: &AtomicU64, amount: u64) {
    let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
        if amount > LIMIT.saturating_sub(old) {
            TRUNCATED.store(true, Ordering::Relaxed);
        }
        Some(old.saturating_add(amount).min(LIMIT))
    });
}

/// Enable once at driver entry, before any operation or worker is started.
/// Nothing reads environment variables on transaction or filesystem paths.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// A same-thread, lexical diagnostic span. It cannot be transferred to a worker.
#[must_use]
pub struct Span {
    start: Option<Instant>,
    metric: Metric,
    depth: usize,
    _same_thread: PhantomData<Rc<()>>,
}

pub fn span(metric: Metric) -> Span {
    let mut result = Span {
        start: None,
        metric,
        depth: 0,
        _same_thread: PhantomData,
    };
    if !ENABLED.load(Ordering::Relaxed) {
        return result;
    }
    let inserted = STACK
        .try_with(|cell| {
            let Ok(mut stack) = cell.try_borrow_mut() else {
                return false;
            };
            if stack.depth == MAX_DEPTH {
                return false;
            }
            let depth = stack.depth;
            stack.frames[depth] = Frame {
                metric,
                children: 0,
            };
            stack.depth += 1;
            result.depth = depth;
            true
        })
        .unwrap_or(false);
    if inserted {
        result.start = Some(Instant::now());
        add(&ACTIVE, 1);
    } else {
        INCONSISTENT.store(true, Ordering::Relaxed);
    }
    result
}

/// Diagnostic context propagated to an I/O worker without adding a timed
/// span or pretending worker time belongs to the caller's exclusive stack.
#[must_use]
pub struct SyncContext {
    previous: (Option<Metric>, usize),
    enabled: bool,
    _same_thread: PhantomData<Rc<()>>,
}

pub fn sync_context(metric: Metric) -> SyncContext {
    let mut result = SyncContext {
        previous: (None, 0),
        enabled: false,
        _same_thread: PhantomData,
    };
    if !ENABLED.load(Ordering::Relaxed) {
        return result;
    }
    let installed = SYNC_CONTEXT
        .try_with(|slot| {
            let previous = slot.get();
            if previous.1 >= MAX_DEPTH {
                return false;
            }
            result.previous = previous;
            slot.set((Some(metric), previous.1 + 1));
            true
        })
        .unwrap_or(false);
    result.enabled = installed;
    if !installed {
        INCONSISTENT.store(true, Ordering::Relaxed);
    }
    result
}

impl Drop for SyncContext {
    fn drop(&mut self) {
        if self.enabled
            && SYNC_CONTEXT
                .try_with(|slot| {
                    if slot.get().1 != self.previous.1 + 1 {
                        INCONSISTENT.store(true, Ordering::Relaxed);
                    }
                    slot.set(self.previous);
                })
                .is_err()
        {
            INCONSISTENT.store(true, Ordering::Relaxed);
        }
    }
}

/// Attribute an actual sync call to the nearest enclosing publication/lock.
/// Directory walks, validation, callbacks and fixture pauses remain outside it.
pub fn sync_span(file: bool) -> Span {
    if !ENABLED.load(Ordering::Relaxed) {
        return span(if file {
            Metric::FileSync
        } else {
            Metric::DirectorySync
        });
    }
    let context = STACK
        .try_with(|cell| {
            let Ok(stack) = cell.try_borrow() else {
                return None;
            };
            stack.frames[..stack.depth].iter().rev().find_map(|frame| {
                Some(match frame.metric {
                    Metric::PlanPublish
                    | Metric::JournalFullPublish
                    | Metric::JournalProgressPublish => {
                        if file {
                            Metric::JournalFileSync
                        } else {
                            Metric::JournalDirectorySync
                        }
                    }
                    Metric::BlobPublish => {
                        if file {
                            Metric::BlobFileSync
                        } else {
                            Metric::BlobDirectorySync
                        }
                    }
                    Metric::LockAcquire | Metric::LockAcquireWaiting | Metric::LockRelease => {
                        if file {
                            Metric::LockFileSync
                        } else {
                            Metric::LockDirectorySync
                        }
                    }
                    Metric::PinLocked => {
                        if file {
                            Metric::PinFileSync
                        } else {
                            Metric::PinDirectorySync
                        }
                    }
                    Metric::NamespaceMove | Metric::NamespaceUnlink | Metric::NamespaceRmdir
                        if !file =>
                    {
                        Metric::NamespaceDirectorySync
                    }
                    _ => return None,
                })
            })
        })
        .ok()
        .flatten();
    let context = context.or_else(|| {
        SYNC_CONTEXT
            .try_with(|slot| match slot.get().0 {
                Some(Metric::JournalProgressPublish) => Some(if file {
                    Metric::JournalFileSync
                } else {
                    Metric::JournalDirectorySync
                }),
                _ => None,
            })
            .ok()
            .flatten()
    });
    span(context.unwrap_or(if file {
        Metric::FileSync
    } else {
        Metric::DirectorySync
    }))
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(start) = self.start else { return };
        let raw = start.elapsed().as_nanos();
        if raw > u128::from(LIMIT) {
            TRUNCATED.store(true, Ordering::Relaxed);
        }
        let elapsed = raw.min(u128::from(LIMIT)) as u64;
        let children = STACK
            .try_with(|cell| {
                let Ok(mut stack) = cell.try_borrow_mut() else {
                    return None;
                };
                if stack.depth != self.depth + 1 {
                    return None;
                }
                let children = stack.frames[self.depth].children;
                stack.depth -= 1;
                if self.depth > 0 {
                    let parent = &mut stack.frames[self.depth - 1];
                    if elapsed > LIMIT.saturating_sub(parent.children) {
                        TRUNCATED.store(true, Ordering::Relaxed);
                    }
                    parent.children = parent.children.saturating_add(elapsed).min(LIMIT);
                }
                Some(children)
            })
            .ok()
            .flatten();
        let exclusive = match children {
            Some(children) if children <= elapsed => elapsed - children,
            _ => {
                INCONSISTENT.store(true, Ordering::Relaxed);
                0
            }
        };
        let counter = &COUNTERS[self.metric as usize];
        add(&counter.count, 1);
        add(&counter.inclusive, elapsed);
        add(&counter.exclusive, exclusive);
        let _ = ACTIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            if old == 0 {
                INCONSISTENT.store(true, Ordering::Relaxed);
            }
            Some(old.saturating_sub(1))
        });
    }
}

/// Call only after all spans/workers finish. Absence of this record means totals
/// are unavailable (SIGKILL, panic, or the driver's explicit pause-EOF exit).
/// Counts include failed attempts. Zero rows are retained for a fixed schema.
pub fn summary() -> Option<JsonObject> {
    if !ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    let active = ACTIVE.load(Ordering::Relaxed);
    Some(JsonObject::from([
        ("kind", JsonValue::from("profile")),
        ("version", JsonValue::Int(1)),
        ("complete", JsonValue::Bool(active == 0)),
        (
            "inconsistent",
            JsonValue::Bool(INCONSISTENT.load(Ordering::Relaxed)),
        ),
        (
            "truncated",
            JsonValue::Bool(TRUNCATED.load(Ordering::Relaxed)),
        ),
        ("active_spans", JsonValue::Int(active.min(LIMIT) as i64)),
        (
            "metrics",
            JsonValue::Array(
                METRICS
                    .iter()
                    .map(|(metric, name)| {
                        let c = &COUNTERS[*metric as usize];
                        JsonValue::Object(JsonObject::from([
                            ("name", JsonValue::from(*name)),
                            (
                                "count",
                                JsonValue::Int(c.count.load(Ordering::Relaxed) as i64),
                            ),
                            (
                                "inclusive_ns",
                                JsonValue::Int(c.inclusive.load(Ordering::Relaxed) as i64),
                            ),
                            (
                                "exclusive_ns",
                                JsonValue::Int(c.exclusive.load(Ordering::Relaxed) as i64),
                            ),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]))
}
