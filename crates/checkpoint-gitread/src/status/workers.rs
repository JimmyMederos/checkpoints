//! Scoped worker scheduling and caller-side status overlap.

use super::WorktreeChangeKind;
use crate::budget::Budget;
use crate::error::{ct, io_err, Reason, Result};
use crate::index::IndexEntry;
use crate::retained::{Buffer, Charged};

pub(super) type ScanRows = Charged<Vec<(usize, WorktreeChangeKind)>>;
pub(super) type ScanResult = Result<ScanRows>;

#[derive(Debug, Clone, Copy)]
pub(super) struct WorkerPlan {
    pub(super) per: usize,
    pub(super) workers: usize,
}

impl WorkerPlan {
    pub(super) fn new(entries: usize, selected: usize) -> Self {
        let selected = selected.max(1).min(entries.max(1));
        let per = entries.div_ceil(selected).max(1);
        Self {
            per,
            workers: entries.div_ceil(per),
        }
    }
}

fn worker_storage_bytes<R>(workers: usize) -> Result<u64> {
    fn bytes<T>(count: usize) -> Result<u64> {
        std::alloc::Layout::array::<T>(count)
            .ok()
            .and_then(|layout| u64::try_from(layout.size()).ok())
            .ok_or_else(|| {
                crate::error::CannotTell::new(
                    Reason::BudgetMemory,
                    "work-tree worker container layout overflow",
                )
            })
    }
    let roots = bytes::<R>(workers)?;
    let handles = bytes::<std::thread::ScopedJoinHandle<'_, ScanResult>>(workers)?;
    let results = bytes::<ScanResult>(workers)?;
    roots
        .checked_add(handles)
        .and_then(|n| n.checked_add(results))
        .ok_or_else(|| {
            crate::error::CannotTell::new(
                Reason::BudgetMemory,
                "work-tree worker container size overflow",
            )
        })
}

fn worker_vec<T>(capacity: usize) -> Result<Vec<T>> {
    let mut out = Vec::new();
    out.try_reserve_exact(capacity).map_err(|_| {
        crate::error::CannotTell::new(Reason::BudgetMemory, "allocate work-tree worker container")
    })?;
    Ok(out)
}

struct WorkerHandles<'scope> {
    handles: Vec<std::thread::ScopedJoinHandle<'scope, ScanResult>>,
}

impl Drop for WorkerHandles<'_> {
    fn drop(&mut self) {
        // Explicitly join remaining workers during caller unwinding before
        // the other backing containers drop. The outer scope also waits for
        // children; this guard establishes that earlier storage-drop ordering.
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Fixed root/handle/result-container payloads only. Backend-root internals,
/// thread runtime allocations/stacks remain outside this charge. Worker result
/// buffers have separate storage-bound admissions. The reservation outlives the scope and all its joins.
pub(super) fn scan_workers_with<R, Open, Run, BeforeSpawn>(
    entries: &[&IndexEntry],
    plan: WorkerPlan,
    b: &Budget,
    open: Open,
    run: Run,
    before_spawn: BeforeSpawn,
) -> ScanResult
where
    R: Send,
    Open: FnMut() -> Result<R>,
    Run: Fn(R, usize, &[&IndexEntry]) -> ScanResult + Sync,
    BeforeSpawn: FnMut(usize) -> std::io::Result<()>,
{
    scan_workers_during_with(entries, plan, b, open, run, before_spawn, || Ok(()))
        .map(|(_, rows)| rows)
}

/// Run `during` on the caller while the existing scoped scan workers execute.
/// Caller errors take priority, but no result is selected before every join.
fn scan_workers_during_with<R, Open, Run, BeforeSpawn, During, T>(
    entries: &[&IndexEntry],
    plan: WorkerPlan,
    b: &Budget,
    mut open: Open,
    run: Run,
    mut before_spawn: BeforeSpawn,
    during: During,
) -> Result<(T, ScanRows)>
where
    R: Send,
    Open: FnMut() -> Result<R>,
    Run: Fn(R, usize, &[&IndexEntry]) -> ScanResult + Sync,
    BeforeSpawn: FnMut(usize) -> std::io::Result<()>,
    During: FnOnce() -> Result<T>,
{
    let admission = (|| {
        b.tick()?;
        b.reserve(worker_storage_bytes::<R>(plan.workers)?)
    })();
    let mut containers = match admission {
        Ok(memory) => Some(memory),
        Err(error) => {
            during()?;
            return Err(error);
        }
    };
    std::thread::scope(|scope| {
        let preparation = (|| {
            b.tick()?;
            let mut roots = worker_vec(plan.workers)?;
            b.tick()?;
            let results: Vec<ScanResult> = worker_vec(plan.workers)?;
            b.tick()?;
            let handles = WorkerHandles {
                handles: worker_vec(plan.workers)?,
            };
            for _ in 0..plan.workers {
                b.tick()?;
                roots.push(open()?);
            }
            Ok((roots, results, handles))
        })();
        let (roots, results, handles) = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                // Preparation started no worker. Drop all its storage and
                // admission before the caller attempts staged validation.
                drop(containers.take());
                during()?;
                return Err(error);
            }
        };
        let mut roots = roots;
        let mut results = results;
        // Declared last: unwinding joins children before either other
        // container is dropped. roots.drain() keeps its backing storage here.
        let mut handles = handles;
        let mut failure = None;
        let mut offset = 0usize;
        for (worker, (root, chunk)) in roots.drain(..).zip(entries.chunks(plan.per)).enumerate() {
            if let Err(error) = b.tick() {
                failure = Some(error);
                break;
            }
            let base = offset;
            offset += chunk.len();
            let run = &run;
            let started = before_spawn(worker).and_then(|()| {
                std::thread::Builder::new().spawn_scoped(scope, move || run(root, base, chunk))
            });
            match started {
                Ok(handle) => handles.handles.push(handle),
                Err(error) => {
                    failure = Some(io_err(&error, "spawn work-tree worker"));
                    break;
                }
            }
        }
        let caller = during();
        // No early return after launching: every started worker is joined,
        // even when preparation/spawn or another worker failed or panicked.
        for handle in handles.handles.drain(..) {
            results.push(
                handle.join().unwrap_or_else(|_| {
                    ct(Reason::Unsupported, "a work-tree worker thread panicked")
                }),
            );
        }
        let caller = caller?;
        if let Some(error) = failure {
            return Err(error);
        }
        let mut all = Buffer::new(b);
        for result in results {
            for row in result?.iter().copied() {
                all.push(row)?;
            }
        }
        Ok((caller, all.finish()))
    })
}

fn status_overlap_plan(entries: usize, selected: usize) -> Option<WorkerPlan> {
    (entries >= 4096 && selected > 1).then(|| WorkerPlan::new(entries, selected - 1))
}

/// Status reserves one selected execution slot for caller-side staged work.
/// Work-tree-only APIs retain their original worker plan and serial behavior.
pub(super) fn status_scan_during_with<R, Open, Run, During, T>(
    entries: &[&IndexEntry],
    selected: usize,
    b: &Budget,
    mut open: Open,
    run: Run,
    during: During,
) -> Result<(T, ScanRows)>
where
    R: Send,
    Open: FnMut() -> Result<R>,
    Run: Fn(R, usize, &[&IndexEntry]) -> ScanResult + Sync,
    During: FnOnce() -> Result<T>,
{
    if let Some(plan) = status_overlap_plan(entries.len(), selected) {
        scan_workers_during_with(entries, plan, b, open, run, |_| Ok(()), during)
    } else {
        let caller = during()?;
        let rows = run(open()?, 0, entries)?;
        Ok((caller, rows))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/status_workers.rs"]
mod worker_tests;

#[cfg(test)]
use super::prepare_status;
#[cfg(test)]
use crate::index::Index;
#[cfg(test)]
use crate::objects::{MODE_FILE, MODE_GITLINK};

#[cfg(test)]
#[path = "../../tests/unit/status_overlap.rs"]
mod overlap_tests;
