//! Actual buffer-capacity reservations held through ordered consumption.

use std::sync::{Condvar, Mutex};

use super::ordered::run_pipelined_with_cancel;

struct BufferState {
    oldest: usize,
    // u128 keeps budget + per-file limit exact even for u64 overrides.
    total: u128,
    charged: Vec<u64>,
    stop: bool,
    #[cfg(test)]
    waiting: usize,
    #[cfg(test)]
    peak: u128,
}

struct BufferBudget {
    limit: u64,
    per_file: u64,
    state: Mutex<BufferState>,
    changed: Condvar,
    #[cfg(test)]
    blocked: Condvar,
}

impl BufferBudget {
    fn new(limit: u64, per_file: u64, items: usize) -> Self {
        Self {
            limit,
            per_file,
            state: Mutex::new(BufferState {
                oldest: 0,
                total: 0,
                charged: vec![0; items],
                stop: false,
                #[cfg(test)]
                waiting: 0,
                #[cfg(test)]
                peak: 0,
            }),
            changed: Condvar::new(),
            #[cfg(test)]
            blocked: Condvar::new(),
        }
    }

    #[cfg(test)]
    fn wait_for_blocked(&self, count: usize) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (state, _) = self
            .blocked
            .wait_timeout_while(state, std::time::Duration::from_secs(2), |state| {
                state.waiting < count
            })
            .unwrap_or_else(|p| p.into_inner());
        state.waiting >= count
    }

    fn cancel(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).stop = true;
        self.changed.notify_all();
    }

    fn consumed(&self, index: usize) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.total -= u128::from(state.charged[index]);
        state.charged[index] = 0;
        state.oldest = index + 1;
        drop(state);
        self.changed.notify_all();
    }
}

/// A reservation for one work item's buffer. Set its complete capacity
/// BEFORE allocating, or set zero AFTER dropping an unstable attempt.
/// The final reservation belongs to the pipeline until consumption finishes.
pub(crate) struct BufferReservation<'a> {
    budget: &'a BufferBudget,
    index: usize,
}

impl BufferReservation<'_> {
    /// False means an earlier consumer failure or a panic cancelled the run.
    pub(crate) fn reserve(&mut self, bytes: u64) -> bool {
        assert!(
            bytes <= self.budget.per_file,
            "buffer exceeds its file limit"
        );
        let mut state = self.budget.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            // Releasing a dropped retry buffer remains valid after cancel.
            let other = state.total - u128::from(state.charged[self.index]);
            let prospective = other + u128::from(bytes);
            if bytes == 0
                || (!state.stop
                    && (self.index == state.oldest || prospective <= u128::from(self.budget.limit)))
            {
                state.total = prospective;
                state.charged[self.index] = bytes;
                #[cfg(test)]
                {
                    state.peak = state.peak.max(prospective);
                }
                let active = !state.stop;
                drop(state);
                self.budget.changed.notify_all();
                return active;
            }
            if state.stop {
                return false;
            }
            #[cfg(test)]
            {
                state.waiting += 1;
                self.budget.blocked.notify_one();
            }
            state = self
                .budget
                .changed
                .wait(state)
                .unwrap_or_else(|p| p.into_inner());
            #[cfg(test)]
            {
                state.waiting -= 1;
            }
        }
    }
}

/// Actual-capacity accounting around the ordered pipeline. `work` must
/// reserve before allocating and drop old buffers before changing a retry's
/// reservation. `None` is reserved for cancellation, never a normal result.
/// Total charged capacity is at most `byte_budget + max_file_bytes`; only
/// the oldest item can use the extra allowance. Scratch/metadata and memory
/// retained by the sink are outside this buffer bound.
pub(crate) fn run_buffered<T, R, E>(
    items: &[T],
    threads: usize,
    byte_budget: u64,
    max_file_bytes: u64,
    estimate: impl Fn(&T) -> u64 + Sync,
    work: impl Fn(&T, &mut BufferReservation<'_>) -> Option<R> + Sync,
    consume: impl FnMut(usize, R) -> Result<(), E>,
) -> Result<(), E>
where
    T: Sync,
    R: Send,
{
    let budget = BufferBudget::new(byte_budget, max_file_bytes, items.len());
    run_buffered_with_budget(items, threads, &budget, estimate, work, consume)
}

fn run_buffered_with_budget<T, R, E>(
    items: &[T],
    threads: usize,
    budget: &BufferBudget,
    estimate: impl Fn(&T) -> u64 + Sync,
    work: impl Fn(&T, &mut BufferReservation<'_>) -> Option<R> + Sync,
    mut consume: impl FnMut(usize, R) -> Result<(), E>,
) -> Result<(), E>
where
    T: Sync,
    R: Send,
{
    let indices: Vec<_> = (0..items.len()).collect();
    run_pipelined_with_cancel(
        &indices,
        threads,
        budget.limit,
        &|| budget.cancel(),
        |&index| estimate(&items[index]),
        |&index| {
            let mut reservation = BufferReservation { budget, index };
            work(&items[index], &mut reservation)
        },
        |index, result| {
            let step = match result {
                Some(result) => consume(index, result),
                // Cancellation came from an earlier failure or a worker
                // panic. The ordered pipeline stops or propagates that panic.
                None => Ok(()),
            };
            if step.is_err() {
                budget.cancel();
            }
            // The callback has returned and its result buffer is gone.
            budget.consumed(index);
            step
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{run_buffered, run_buffered_with_budget, BufferBudget};
    #[cfg(target_os = "linux")]
    use crate::pipeline::MAX_AHEAD_ITEMS;

    fn finishes(f: impl FnOnce() + Send + 'static) {
        let (send, receive) = std::sync::mpsc::channel();
        let runner = std::thread::spawn(move || {
            f();
            send.send(()).unwrap();
        });
        receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the bounded run must finish and join");
        runner.join().unwrap();
    }

    struct Resident<'a> {
        bytes: Vec<u8>,
        live: &'a std::sync::atomic::AtomicU64,
    }

    impl<'a> Resident<'a> {
        fn track(
            bytes: Vec<u8>,
            live: &'a std::sync::atomic::AtomicU64,
            peak: &std::sync::atomic::AtomicU64,
        ) -> Self {
            use std::sync::atomic::Ordering;
            let now =
                live.fetch_add(bytes.capacity() as u64, Ordering::SeqCst) + bytes.capacity() as u64;
            peak.fetch_max(now, Ordering::SeqCst);
            Self { bytes, live }
        }
    }

    impl Drop for Resident<'_> {
        fn drop(&mut self) {
            self.live.fetch_sub(
                self.bytes.capacity() as u64,
                std::sync::atomic::Ordering::SeqCst,
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn grown_files_cannot_fill_the_item_window_with_unaccounted_buffers() {
        finishes(|| {
            use std::sync::atomic::{AtomicU64, Ordering};
            const BYTES: u64 = 4096;
            const BUDGET: u64 = BYTES * 2;
            std::fs::create_dir_all(std::env::temp_dir()).unwrap();
            let path =
                std::env::temp_dir().join(format!("ckpt-grown-buffers-{}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            struct Cleanup(std::path::PathBuf);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let _cleanup = Cleanup(path.clone());
            let items: Vec<_> = (0..MAX_AHEAD_ITEMS + 16)
                .map(|i| format!("{i:04}"))
                .collect();
            for name in &items {
                std::fs::write(path.join(name), []).unwrap();
            }
            struct Grow(std::path::PathBuf);
            impl crate::stable_read::RaceProbe for Grow {
                fn on_observed(&self, rel: &str) {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(self.0.join(rel))
                        .unwrap()
                        .set_len(BYTES)
                        .unwrap();
                }
            }
            let root = checkpoint_fs::StdRootedDir::open(&path).unwrap();
            let probe = Grow(path);
            let budget = BufferBudget::new(BUDGET, BYTES, items.len());
            let live = AtomicU64::new(0);
            let peak = AtomicU64::new(0);
            let mut blocked = false;
            let mut seen = Vec::new();
            run_buffered_with_budget(
                &items,
                4,
                &budget,
                |_| 0, // Every walk-time size is now stale.
                |name, reservation| {
                    crate::stable_read::read_buffered_reserved(
                        &root,
                        name,
                        BYTES,
                        &probe,
                        reservation,
                    )
                    .unwrap()
                    .map(|buffered| Resident::track(buffered.bytes, &live, &peak))
                },
                |index, resident| -> Result<(), ()> {
                    if index == 0 {
                        blocked = budget.wait_for_blocked(4);
                        if !blocked {
                            return Err(());
                        }
                        assert!((BUDGET..=BUDGET + BYTES).contains(&live.load(Ordering::SeqCst)));
                    }
                    assert_eq!(resident.bytes.len(), BYTES as usize);
                    assert!(resident.bytes.iter().all(|&byte| byte == 0));
                    seen.push(index);
                    drop(resident);
                    Ok(())
                },
            )
            .unwrap();
            assert!(blocked, "actual-capacity admission must block all workers");
            // A younger reader can reserve first, before item 0 reaches
            // allocation; item 0 may then use its one-file allowance.
            assert!(peak.load(Ordering::SeqCst) <= BUDGET + BYTES);
            assert_eq!(live.load(Ordering::SeqCst), 0);
            assert_eq!(seen, (0..items.len()).collect::<Vec<_>>());
        });
    }

    #[test]
    fn oldest_growth_uses_one_configured_allowance_without_deadlock() {
        finishes(|| {
            use std::sync::atomic::{AtomicU64, Ordering};
            const BUDGET: u64 = 8;
            const CAP: u64 = 32;
            let budget = BufferBudget::new(BUDGET, CAP, 20);
            let live = AtomicU64::new(0);
            let peak = AtomicU64::new(0);
            let initial_drop = AtomicU64::new(0);
            let mut allowance_seen = false;
            let mut seen = Vec::new();
            run_buffered_with_budget(
                &(0..20).collect::<Vec<_>>(),
                4,
                &budget,
                |_| 0,
                |&item, reservation| {
                    if !reservation.reserve(4) {
                        return None;
                    }
                    let mut resident = Resident::track(vec![0; 4], &live, &peak);
                    if item == 0 {
                        assert!(
                            budget.wait_for_blocked(3),
                            "younger buffers must fill the budget"
                        );
                        // A retry drops the old allocation BEFORE changing its
                        // charge or allocating the larger observation. The
                        // younger buffers are parked, so `live` moves only by
                        // this drop; how many there are depends on whether a
                        // younger reader reserved before item 0 did.
                        let before = live.load(Ordering::SeqCst);
                        drop(resident);
                        initial_drop.store(before - live.load(Ordering::SeqCst), Ordering::SeqCst);
                        if !reservation.reserve(0) || !reservation.reserve(CAP) {
                            return None;
                        }
                        resident = Resident::track(vec![0; CAP as usize], &live, &peak);
                    }
                    Some(resident)
                },
                |index, resident| -> Result<(), ()> {
                    if index == 0 {
                        allowance_seen = budget.state.lock().unwrap().total > u128::from(BUDGET);
                        assert_eq!(resident.bytes.len(), CAP as usize);
                    }
                    seen.push(index);
                    drop(resident);
                    Ok(())
                },
            )
            .unwrap();
            assert!(
                allowance_seen,
                "the oldest-item progress allowance must actually be used"
            );
            assert_eq!(initial_drop.load(Ordering::SeqCst), 4);
            assert!(peak.load(Ordering::SeqCst) <= BUDGET + CAP);
            assert_eq!(live.load(Ordering::SeqCst), 0);
            assert_eq!(seen, (0..20).collect::<Vec<_>>());
        });
    }

    #[test]
    fn actual_capacity_waiters_cancel_on_consumer_error_and_panics() {
        let (send, receive) = std::sync::mpsc::channel();
        let runner = std::thread::spawn(move || {
            for failure in ["error", "consumer panic", "worker panic"] {
                let budget = BufferBudget::new(1, 1, 20);
                let reached = std::sync::atomic::AtomicBool::new(false);
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_buffered_with_budget(
                        &(0..20).collect::<Vec<_>>(),
                        4,
                        &budget,
                        |_| 0,
                        |&item, reservation| {
                            if !reservation.reserve(1) {
                                return None;
                            }
                            if failure == "worker panic" && item == 0 {
                                reached.store(
                                    budget.wait_for_blocked(3),
                                    std::sync::atomic::Ordering::SeqCst,
                                );
                                panic!("worker panic");
                            }
                            Some(vec![item as u8])
                        },
                        |_, _| -> Result<(), &'static str> {
                            reached.store(
                                budget.wait_for_blocked(4),
                                std::sync::atomic::Ordering::SeqCst,
                            );
                            if failure == "consumer panic" {
                                panic!("consumer panic");
                            }
                            Err("first consumer error")
                        },
                    )
                }));
                assert!(
                    reached.load(std::sync::atomic::Ordering::SeqCst),
                    "{failure}: admission never blocked"
                );
                if failure == "error" {
                    assert_eq!(outcome.unwrap(), Err("first consumer error"));
                } else {
                    assert!(outcome.is_err(), "{failure}: panic must propagate");
                }
            }
            send.send(()).unwrap();
        });
        receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("actual-capacity cancellation must wake and join workers");
        runner.join().unwrap();
    }

    #[test]
    fn actual_accounting_handles_zero_one_threads_zero_budget_and_large_limits() {
        for threads in [0, 1, 4] {
            for limit in [0, u64::MAX] {
                let mut seen = Vec::new();
                run_buffered(
                    &[0, 1, 2],
                    threads,
                    limit,
                    u64::MAX,
                    |_| 0,
                    |&item, reservation| reservation.reserve(1).then(|| vec![item]),
                    |index, bytes| -> Result<(), ()> {
                        seen.push((index, bytes[0]));
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(seen, [(0, 0), (1, 1), (2, 2)]);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "owned mixed-file resource workload; run explicitly in release mode with --nocapture"]
    fn mixed_file_actual_capacity_measurement() {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};
        const MIB: u64 = 1024 * 1024;
        const BUDGET: u64 = 128 * MIB;
        const CAP: u64 = crate::stable_read::MAX_CAPTURE_FILE_BYTES;
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!("ckpt-mixed-buffers-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        let sizes: Vec<_> = std::iter::once(160 * MIB)
            .chain(std::iter::repeat_n(16 * MIB, 4))
            .chain(std::iter::repeat_n(MIB / 4, 259))
            .collect();
        let names: Vec<_> = (0..sizes.len()).map(|i| format!("{i:04}")).collect();
        let mut expected = Vec::new();
        // Materialize actual nonzero extents, not sparse nominal sizes.
        // Fixture writes and independent expected hashes are outside timing.
        for (index, (&size, name)) in sizes.iter().zip(&names).enumerate() {
            let chunk = vec![(index % 251 + 1) as u8; 64 * 1024];
            let mut file = std::fs::File::create(path.join(name)).unwrap();
            let mut hash = Sha256::new();
            for _ in 0..size / chunk.len() as u64 {
                file.write_all(&chunk).unwrap();
                hash.update(&chunk);
            }
            expected.push(format!("{:x}", hash.finalize()));
        }
        let root = checkpoint_fs::StdRootedDir::open(&path).unwrap();
        for hold_oldest in [false, true] {
            for round in 0..3 {
                let budget = BufferBudget::new(BUDGET, CAP, names.len());
                struct Probe<'a> {
                    budget: &'a BufferBudget,
                    hold: bool,
                    witnessed: AtomicBool,
                }
                impl crate::stable_read::RaceProbe for Probe<'_> {
                    fn on_observed(&self, rel: &str) {
                        if self.hold && rel == "0000" {
                            self.witnessed
                                .store(self.budget.wait_for_blocked(3), Ordering::SeqCst);
                        }
                    }
                }
                let probe = Probe {
                    budget: &budget,
                    hold: hold_oldest,
                    witnessed: AtomicBool::new(false),
                };
                let mut files = 0;
                let mut bytes = 0;
                let started = std::time::Instant::now();
                run_buffered_with_budget(
                    &names,
                    4,
                    &budget,
                    |_| 0,
                    |name, reservation| match crate::stable_read::read_buffered_reserved(
                        &root,
                        name,
                        CAP,
                        &probe,
                        reservation,
                    ) {
                        Ok(Some(buffered)) => Some(Ok(buffered)),
                        Ok(None) => None,
                        Err(error) => Some(Err(error)),
                    },
                    |index, result| -> Result<(), checkpoint_format::CheckpointError> {
                        let buffered = result?;
                        assert_eq!(buffered.bytes.len() as u64, sizes[index]);
                        assert_eq!(buffered.bytes.capacity() as u64, sizes[index]);
                        assert_eq!(buffered.hash, expected[index]);
                        files += 1;
                        bytes += buffered.bytes.len() as u64;
                        Ok(())
                    },
                )
                .unwrap();
                let elapsed = started.elapsed();
                let state = budget.state.lock().unwrap();
                assert_eq!(state.total, 0);
                assert!(state.peak <= u128::from(BUDGET) + u128::from(CAP));
                assert_eq!(files, sizes.len());
                assert_eq!(bytes, sizes.iter().sum::<u64>());
                if hold_oldest {
                    assert!(
                        probe.witnessed.load(Ordering::SeqCst),
                        "the younger read-ahead budget must fill before the oldest reserves"
                    );
                    assert_eq!(state.peak, u128::from(BUDGET + sizes[0]));
                }
                eprintln!("capture-buffer-workload mode={} round={round} files={files} source_bytes={bytes} threads=4 estimate_bytes=0 budget_bytes={BUDGET} file_cap_bytes={CAP} peak_charged_bytes={} elapsed_ms={:.3}", if hold_oldest { "held-oldest" } else { "mixed" }, state.peak, elapsed.as_secs_f64() * 1000.0);
            }
        }
    }
}
