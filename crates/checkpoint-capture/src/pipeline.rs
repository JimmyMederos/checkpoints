//! A bounded, ordered read-ahead pipeline.
//!
//! Capture reads and hashes files on worker threads while the calling
//! thread consumes finished files strictly in item order (so the manifest
//! and the pack are byte-identical to a serial run). Workers claim items in
//! order and run ahead of the consumer only while both bounds hold:
//!
//! * at most [`MAX_AHEAD_ITEMS`] items are claimed but not yet consumed;
//! * the estimated bytes of those items steer admission (an item larger
//!   than the whole budget still runs, alone).
//!
//! [`run_buffered`] additionally reserves actual buffer capacity before
//! allocation and retains it through consumption. Only the oldest item may
//! exceed the shared budget, by at most its configured per-file limit. This
//! progress allowance avoids deadlock when that file grows while younger
//! results already hold the budget. The estimate is never the memory law.
//!
//! The item the consumer waits for is always already claimed (claims are
//! in order and the consumer takes them in order), and a worker blocks only
//! on the consumer making progress, so the pipeline cannot deadlock.
//! The first error in item order wins, exactly as in a serial loop. Retiring
//! a failed item cancels further claims; already-claimed work may finish,
//! and the scope joins every worker.

use std::sync::{Condvar, Mutex};

/// Items claimed but not yet consumed, at most.
pub const MAX_AHEAD_ITEMS: usize = 1024;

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

struct State<R> {
    /// Next item to claim.
    next: usize,
    /// Next item whose consumer callback has not finished.
    consumed: usize,
    /// Estimated bytes of items claimed and not yet consumed.
    inflight: u64,
    stop: bool,
    /// Workers parked waiting for the consumer to make room.
    parked: usize,
    results: Vec<Option<R>>,
}

/// Run `work` over `items` on up to `threads` workers, calling `consume`
/// with each result in item order on the calling thread. `estimate` is the
/// expected byte weight of an item (a hint for the memory bound only).
/// Returns the first error `consume` returns (a `work` failure is just a
/// result the consumer turns into an error).
#[cfg(test)]
pub fn run_pipelined<T, R, E>(
    items: &[T],
    threads: usize,
    byte_budget: u64,
    estimate: impl Fn(&T) -> u64 + Sync,
    work: impl Fn(&T) -> R + Sync,
    consume: impl FnMut(usize, R) -> Result<(), E>,
) -> Result<(), E>
where
    T: Sync,
    R: Send,
{
    run_pipelined_with_cancel(items, threads, byte_budget, &|| {}, estimate, work, consume)
}

fn run_pipelined_with_cancel<T, R, E>(
    items: &[T],
    threads: usize,
    byte_budget: u64,
    cancel: &(dyn Fn() + Sync),
    estimate: impl Fn(&T) -> u64 + Sync,
    work: impl Fn(&T) -> R + Sync,
    mut consume: impl FnMut(usize, R) -> Result<(), E>,
) -> Result<(), E>
where
    T: Sync,
    R: Send,
{
    let n = items.len();
    let threads = threads.clamp(1, n.max(1));
    if threads == 1 {
        for (i, item) in items.iter().enumerate() {
            consume(i, work(item))?;
        }
        return Ok(());
    }
    let state = Mutex::new(State {
        next: 0,
        consumed: 0,
        inflight: 0,
        stop: false,
        parked: 0,
        results: (0..n).map(|_| None).collect(),
    });
    // Workers wait here for room; the consumer waits there for its item.
    let room = Condvar::new();
    let ready = Condvar::new();
    let lock = || state.lock().unwrap_or_else(|p| p.into_inner());
    // Either participant can unwind while peers wait on a condition variable.
    // Stop and wake them before the scope joins; leave the panic to propagate.
    struct Bail<'a, R> {
        state: &'a Mutex<State<R>>,
        room: &'a Condvar,
        ready: &'a Condvar,
        cancel: &'a (dyn Fn() + Sync),
    }
    impl<R> Drop for Bail<'_, R> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                self.state.lock().unwrap_or_else(|p| p.into_inner()).stop = true;
                (self.cancel)();
                self.room.notify_all();
                self.ready.notify_all();
            }
        }
    }
    std::thread::scope(|scope| {
        // This guard must unwind before implicit scoped joins, including if
        // spawning a later worker panics after earlier workers have started.
        let _bail = Bail {
            state: &state,
            room: &room,
            ready: &ready,
            cancel,
        };
        for _ in 0..threads {
            scope.spawn(|| {
                let _bail = Bail {
                    state: &state,
                    room: &room,
                    ready: &ready,
                    cancel,
                };
                loop {
                    let i = {
                        let mut st = lock();
                        loop {
                            if st.stop || st.next >= n {
                                return;
                            }
                            let weight = estimate(&items[st.next]);
                            let window = st.next - st.consumed;
                            // The oldest unconsumed item always may start.
                            if window == 0
                                || (window < MAX_AHEAD_ITEMS
                                    && st.inflight.saturating_add(weight) <= byte_budget)
                            {
                                let i = st.next;
                                st.next += 1;
                                st.inflight = st.inflight.saturating_add(weight);
                                break i;
                            }
                            st.parked += 1;
                            st = room.wait(st).unwrap_or_else(|p| p.into_inner());
                            st.parked -= 1;
                        }
                    };
                    let result = work(&items[i]);
                    let mut st = lock();
                    st.results[i] = Some(result);
                    // Only the item the consumer is waiting on matters to it.
                    let wake = st.consumed == i;
                    drop(st);
                    if wake {
                        ready.notify_one();
                    }
                }
            });
        }
        let mut outcome = Ok(());
        for (i, item) in items.iter().enumerate() {
            let result = {
                let mut st = lock();
                loop {
                    if let Some(result) = st.results[i].take() {
                        break result;
                    }
                    if st.stop {
                        // Only a panicking worker stops the run early.
                        return Ok(());
                    }
                    st = ready.wait(st).unwrap_or_else(|p| p.into_inner());
                }
            };
            // Both the item and its bytes stay counted until the consumer is
            // done. Advancing consumed earlier would let window == 0 admit
            // another oversized item while this result is still live.
            let step = consume(i, result);
            let mut st = lock();
            // Publish failure before releasing this item's reservation, so a
            // waiting worker cannot claim newly available capacity first.
            if step.is_err() {
                st.stop = true;
            }
            st.consumed = i + 1;
            st.inflight = st.inflight.saturating_sub(estimate(item));
            let wake = st.parked > 0;
            drop(st);
            if wake {
                room.notify_all();
            }
            if let Err(error) = step {
                outcome = Err(error);
                break;
            }
        }
        lock().stop = true;
        room.notify_all();
        outcome
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
                        // charge or allocating the larger observation.
                        drop(resident);
                        initial_drop.store(live.load(Ordering::SeqCst), Ordering::SeqCst);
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

    struct ParkWitness {
        seen: Mutex<std::collections::HashSet<std::thread::ThreadId>>,
        changed: Condvar,
    }

    impl ParkWitness {
        fn new() -> Self {
            Self {
                seen: Mutex::new(std::collections::HashSet::new()),
                changed: Condvar::new(),
            }
        }

        fn observe(&self) {
            self.seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(std::thread::current().id());
            self.changed.notify_one();
        }

        fn wait_for(&self, count: usize) -> bool {
            let seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
            let (seen, _) = self
                .changed
                .wait_timeout_while(seen, std::time::Duration::from_secs(2), |seen| {
                    seen.len() < count
                })
                .unwrap_or_else(|p| p.into_inner());
            seen.len() == count
        }
    }

    #[test]
    fn freed_capacity_reaches_other_workers_before_slow_work_returns() {
        let (send, receive) = std::sync::mpsc::channel();
        let runner = std::thread::spawn(move || {
            let parked = ParkWitness::new();
            let small = Mutex::new(0);
            let changed = Condvar::new();
            let mut observed_parked = false;
            let mut before = 0;
            let mut seen = Vec::new();
            let mut overlap = Vec::new();
            let result = run_pipelined(
                &[0, 1, 2, 3],
                4,
                3,
                |&item| {
                    if item == 1 {
                        // Under the admission mutex, item 0 still holds the
                        // whole budget. Each distinct observer must park.
                        parked.observe();
                    }
                    if item == 0 {
                        3
                    } else {
                        1
                    }
                },
                |&item| {
                    if item == 0 {
                        return (item, true);
                    }
                    let mut started = small.lock().unwrap_or_else(|p| p.into_inner());
                    *started += 1;
                    changed.notify_all();
                    let (started, _) = changed
                        .wait_timeout_while(started, std::time::Duration::from_secs(2), |n| *n < 3)
                        .unwrap_or_else(|p| p.into_inner());
                    (item, *started == 3)
                },
                |_, (item, together)| {
                    seen.push(item);
                    overlap.push(together);
                    if item == 0 {
                        observed_parked = parked.wait_for(4);
                        before = *small.lock().unwrap_or_else(|p| p.into_inner());
                        if !observed_parked || before != 0 {
                            return Err(());
                        }
                    }
                    Ok(())
                },
            );
            send.send((observed_parked, before, seen, overlap, result))
                .unwrap();
        });
        let (parked, before, seen, overlap, result) = receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the capacity-handoff witness must finish and join");
        runner.join().unwrap();
        assert!(
            parked,
            "all four distinct workers must reach blocked admission"
        );
        assert_eq!(before, 0, "the initial reservation must prevent preclaims");
        assert_eq!(result, Ok(()));
        assert_eq!(seen, [0, 1, 2, 3]);
        assert!(
            overlap.into_iter().all(|together| together),
            "all three small jobs must enter before any returns"
        );
    }

    #[test]
    fn zero_weight_results_keep_the_item_window_through_consumption() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (send, receive) = std::sync::mpsc::channel();
        let runner = std::thread::spawn(move || {
            struct Resident<'a> {
                item: usize,
                live: &'a AtomicUsize,
            }
            impl Drop for Resident<'_> {
                fn drop(&mut self) {
                    self.live.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let parked = ParkWitness::new();
            let live = AtomicUsize::new(0);
            let peak = AtomicUsize::new(0);
            let mut observed_parked = false;
            let mut held = 0;
            let mut seen = Vec::new();
            let items: Vec<_> = (0..MAX_AHEAD_ITEMS + 32).collect();
            let result = run_pipelined(
                &items,
                4,
                0,
                |&item| {
                    if item == MAX_AHEAD_ITEMS {
                        parked.observe();
                    }
                    0
                },
                |&item| {
                    let count = live.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(count, Ordering::SeqCst);
                    Resident { item, live: &live }
                },
                |_, resident| {
                    seen.push(resident.item);
                    if resident.item == 0 {
                        observed_parked = parked.wait_for(4);
                        held = live.load(Ordering::SeqCst);
                        if !observed_parked {
                            return Err(());
                        }
                    }
                    drop(resident);
                    Ok(())
                },
            );
            send.send((
                observed_parked,
                held,
                peak.load(Ordering::SeqCst),
                live.load(Ordering::SeqCst),
                seen,
                result,
            ))
            .unwrap();
        });
        let (parked, held, peak, live, seen, result) = receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the zero-weight item-window witness must finish and join");
        runner.join().unwrap();
        assert!(
            parked,
            "all four distinct workers must reach the full item window"
        );
        assert_eq!(held, MAX_AHEAD_ITEMS);
        assert_eq!(peak, MAX_AHEAD_ITEMS);
        assert_eq!(live, 0);
        assert_eq!(result, Ok(()));
        assert_eq!(seen, (0..MAX_AHEAD_ITEMS + 32).collect::<Vec<_>>());
    }

    #[test]
    fn results_arrive_in_item_order() {
        let items: Vec<u64> = (0..500).collect();
        let mut seen = Vec::new();
        run_pipelined(
            &items,
            8,
            1000,
            |_| 100,
            |&x| {
                if x % 7 == 0 {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                x * 2
            },
            |i, r| -> Result<(), ()> {
                assert_eq!(r, items[i] * 2);
                seen.push(i);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen, (0..500).collect::<Vec<_>>());
    }

    #[test]
    fn first_error_in_order_wins_and_stops() {
        let items: Vec<u64> = (0..200).collect();
        let started = std::sync::atomic::AtomicUsize::new(0);
        let r = run_pipelined(
            &items,
            4,
            u64::MAX,
            |_| 1,
            |&x| {
                started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                x
            },
            |i, _| if i == 10 { Err(i) } else { Ok(()) },
        );
        assert_eq!(r, Err(10));
    }

    #[test]
    fn callback_error_finishes_with_a_one_item_budget() {
        let (send, receive) = std::sync::mpsc::channel();
        let runner = std::thread::spawn(move || {
            let items: Vec<usize> = (0..32).collect();
            let mut consumed = Vec::new();
            let result = run_pipelined(
                &items,
                4,
                1,
                |_| 1,
                |&item| item,
                |index, item| {
                    consumed.push(item);
                    if index == 3 {
                        Err(index)
                    } else {
                        Ok(())
                    }
                },
            );
            send.send((result, consumed)).unwrap();
        });
        let (result, consumed) = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("callback failure must stop and join the bounded pipeline");
        runner.join().unwrap();
        assert_eq!(result, Err(3));
        assert_eq!(consumed, [0, 1, 2, 3]);
    }

    #[test]
    fn callback_error_cancels_before_releasing_capacity() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (send, receive) = std::sync::mpsc::channel();
        let runner = std::thread::spawn(move || {
            let mut observations = Vec::new();
            for _ in 0..128 {
                let started = AtomicUsize::new(0);
                let blocked = Mutex::new(false);
                let changed = Condvar::new();
                let mut before = 0;
                let mut observed_blocked = false;
                let mut consumed = Vec::new();
                let result = run_pipelined(
                    &[0, 1, 2, 3],
                    4,
                    1,
                    |&item| {
                        if item == 1 {
                            // estimate runs under the admission lock. While
                            // callback 0 holds budget 1, this cannot be a claim.
                            *blocked.lock().unwrap_or_else(|p| p.into_inner()) = true;
                            changed.notify_one();
                        }
                        1
                    },
                    |&item| {
                        started.fetch_add(1, Ordering::SeqCst);
                        item
                    },
                    |_, item| {
                        consumed.push(item);
                        let seen = blocked.lock().unwrap_or_else(|p| p.into_inner());
                        let (seen, _) = changed
                            .wait_timeout_while(seen, std::time::Duration::from_secs(1), |seen| {
                                !*seen
                            })
                            .unwrap_or_else(|p| p.into_inner());
                        observed_blocked = *seen;
                        before = started.load(Ordering::SeqCst);
                        Err(item)
                    },
                );
                observations.push((
                    observed_blocked,
                    before,
                    started.load(Ordering::SeqCst),
                    consumed,
                    result,
                ));
            }
            send.send(observations).unwrap();
        });
        let observations = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("consumer failure must cancel and join parked workers");
        runner.join().unwrap();
        for (blocked, before, started, consumed, result) in observations {
            assert!(blocked, "the test must reach blocked admission");
            assert_eq!(before, 1, "the reservation must prevent preclaims");
            assert_eq!(result, Err(0));
            assert_eq!(consumed, [0]);
            assert_eq!(
                started, 1,
                "failure must not expose capacity for a new claim"
            );
        }
    }

    #[test]
    fn oversize_items_run_alone_without_deadlock() {
        let items = vec![10u64; 40];
        let mut count = 0;
        run_pipelined(
            &items,
            6,
            5,
            |&x| x,
            |&x| x,
            |_, _| -> Result<(), ()> {
                count += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(count, 40);
    }

    #[test]
    fn bytes_in_flight_stay_bounded() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let live = AtomicU64::new(0);
        let peak = AtomicU64::new(0);
        let items = vec![10u64; 300];
        run_pipelined(
            &items,
            8,
            50,
            |&x| x,
            |&x| {
                let now = live.fetch_add(x, Ordering::SeqCst) + x;
                peak.fetch_max(now, Ordering::SeqCst);
                x
            },
            |_, x| -> Result<(), ()> {
                live.fetch_sub(x, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap();
        assert!(peak.load(Ordering::SeqCst) <= 50);
    }

    fn peak_live_results_with_slow_consumer(weight: u64) -> usize {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Resident<'a>(&'a AtomicUsize);
        impl Drop for Resident<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }

        let live = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let items = vec![weight; 2048];
        run_pipelined(
            &items,
            2,
            1,
            |&weight| weight,
            |_| {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                Resident(&live)
            },
            |_, resident| -> Result<(), ()> {
                // Publishing may take time while it still owns the result.
                // Do not assert inside this callback: finish and join the
                // real pipeline before evaluating the observed peak.
                std::thread::sleep(std::time::Duration::from_micros(25));
                drop(resident);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(live.load(Ordering::SeqCst), 0);
        peak.load(Ordering::SeqCst)
    }

    #[test]
    fn a_consumer_keeps_its_byte_reservation_until_it_returns() {
        assert_eq!(peak_live_results_with_slow_consumer(1), 1);
    }

    #[test]
    fn an_oversize_result_stays_alone_through_consumption() {
        assert_eq!(peak_live_results_with_slow_consumer(2), 1);
    }

    #[test]
    fn a_panicking_worker_propagates_instead_of_hanging() {
        let items: Vec<u64> = (0..64).collect();
        let outcome = std::panic::catch_unwind(|| {
            let _ = run_pipelined(
                &items,
                4,
                u64::MAX,
                |_| 1,
                |&x| {
                    assert!(x != 5, "boom");
                    x
                },
                |_, _| -> Result<(), ()> { Ok(()) },
            );
        });
        assert!(outcome.is_err());
    }
    #[test]
    fn a_panicking_consumer_propagates_instead_of_hanging() {
        let (send, receive) = std::sync::mpsc::channel();
        let runner = std::thread::spawn(move || {
            let items: Vec<usize> = (0..64).collect();
            let outcome = std::panic::catch_unwind(|| {
                let _ = run_pipelined(
                    &items,
                    4,
                    1,
                    |_| 1,
                    |&item| item,
                    |_, _| -> Result<(), ()> {
                        std::panic::panic_any("original consumer panic");
                    },
                );
            });
            let payload = outcome
                .expect_err("the consumer must panic")
                .downcast::<&'static str>()
                .expect("the original consumer panic payload must propagate");
            send.send(*payload).unwrap();
        });
        let payload = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("consumer unwind must stop and join the bounded pipeline");
        runner.join().unwrap();
        assert_eq!(payload, "original consumer panic");
    }
}
