//! Four reusable sync workers; only one entry's owned staging can be in flight.
//! Workers receive no source handles or live journal and invoke only file sync;
//! canonical publication stays on the caller thread.
use std::sync::{mpsc, Arc, Mutex};

use checkpoint_format::CheckpointError;
use checkpoint_fs::{PlatformDir, PlatformRootedDir, StagedPublication};

use super::failure;

pub(super) const MAX_RECORDS: usize = 4;
type Staged<'a> = StagedPublication<'a, PlatformDir>;
type Job<'a> = (usize, Staged<'a>);
type Synced<'a> = (usize, Result<Staged<'a>, CheckpointError>);

pub(super) struct SyncPool<'a> {
    jobs: mpsc::SyncSender<Job<'a>>,
    results: mpsc::Receiver<Synced<'a>>,
}

impl<'a> SyncPool<'a> {
    pub fn sync(&self, staged: Vec<Staged<'a>>) -> Result<Vec<Staged<'a>>, CheckpointError> {
        if staged.is_empty() || staged.len() > MAX_RECORDS {
            return Err(failure("invalid bounded progress sync batch"));
        }
        let count = staged.len();
        for (index, staged) in staged.into_iter().enumerate() {
            self.jobs
                .send((index, staged))
                .map_err(|_| failure("progress sync worker stopped"))?;
        }
        let mut completed = Vec::with_capacity(count);
        let mut error = None;
        // Drain every submitted job even on failure: no staged file is still
        // being synced when the caller begins cleanup or another entry.
        for _ in 0..count {
            let (index, result) = self
                .results
                .recv()
                .map_err(|_| failure("progress sync result missing"))?;
            match result {
                Ok(staged) => completed.push((index, staged)),
                Err(failed) if error.is_none() => error = Some(failed),
                Err(_) => {}
            }
        }
        if let Some(error) = error {
            return Err(error);
        }
        completed.sort_by_key(|(index, _)| *index);
        Ok(completed.into_iter().map(|(_, staged)| staged).collect())
    }
}

pub(super) fn with_pool<'root, T>(
    enabled: bool,
    _authority: &'root PlatformRootedDir,
    work: impl FnOnce(Option<&SyncPool<'root>>) -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    with_pool_inner(enabled, _authority, work, |staged| staged.sync_file())
}

#[cfg(test)]
pub(super) fn with_pool_for_test<'root, T>(
    authority: &'root PlatformRootedDir,
    sync: fn(&Staged<'root>) -> Result<(), CheckpointError>,
    work: impl FnOnce(Option<&SyncPool<'root>>) -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    with_pool_inner(true, authority, work, sync)
}

fn with_pool_inner<'root, T>(
    enabled: bool,
    _authority: &'root PlatformRootedDir,
    work: impl FnOnce(Option<&SyncPool<'root>>) -> Result<T, CheckpointError>,
    sync: fn(&Staged<'root>) -> Result<(), CheckpointError>,
) -> Result<T, CheckpointError> {
    if !enabled {
        return work(None);
    }
    std::thread::scope(|scope| {
        let (jobs, receiver) = mpsc::sync_channel::<Job<'root>>(MAX_RECORDS);
        let receiver = Arc::new(Mutex::new(receiver));
        let (results, completed) = mpsc::sync_channel::<Synced<'root>>(MAX_RECORDS);
        let mut workers = Vec::with_capacity(MAX_RECORDS);
        let mut spawn_error = None;
        for index in 0..MAX_RECORDS {
            let receiver = Arc::clone(&receiver);
            let results = results.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("linked-progress-{index}"))
                .spawn_scoped(scope, move || loop {
                    let job = match receiver.lock() {
                        Ok(receiver) => receiver.recv(),
                        Err(_) => break,
                    };
                    let Ok((index, staged)) = job else { break };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _context = checkpoint_fs::profile::sync_context(
                            checkpoint_fs::profile::Metric::JournalProgressPublish,
                        );
                        sync(&staged)
                    }))
                    .unwrap_or_else(|_| Err(failure("bounded progress sync worker panicked")))
                    .map(|()| staged);
                    if results.send((index, result)).is_err() {
                        break;
                    }
                });
            match spawned {
                Ok(worker) => workers.push(worker),
                Err(_) => {
                    spawn_error = Some(failure("cannot start bounded progress sync worker"));
                    break;
                }
            }
        }
        drop(results);
        let pool = SyncPool {
            jobs,
            results: completed,
        };
        let result = match spawn_error {
            Some(error) => Err(error),
            None => work(Some(&pool)),
        };
        // Closing jobs wakes idle workers; closing results lets a worker finish
        // after any caller failure. Join all of them without a scope panic.
        drop(pool);
        let mut worker_error = None;
        for worker in workers {
            if worker.join().is_err() {
                worker_error = Some(failure("bounded progress sync worker panicked"));
            }
        }
        match (result, worker_error) {
            (Err(error), _) => Err(error),
            (Ok(_), Some(error)) => Err(error),
            (Ok(value), None) => Ok(value),
        }
    })
}
