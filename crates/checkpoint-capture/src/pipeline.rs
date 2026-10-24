//! A bounded, ordered read-ahead pipeline.
//!
//! Capture reads and hashes files on worker threads while the calling
//! thread consumes finished files strictly in item order (so the manifest
//! and the pack are byte-identical to a serial run). Workers claim items in
//! order and run ahead of the consumer only while both bounds hold:
//!
//! * at most [`MAX_AHEAD_ITEMS`] items are claimed but not yet consumed;
//! * the estimated bytes of those items stay under the caller's byte
//!   budget (an item larger than the whole budget still runs, alone).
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
pub fn run_pipelined<T, R, E>(
    items: &[T],
    threads: usize,
    byte_budget: u64,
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
    }
    impl<R> Drop for Bail<'_, R> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                self.state.lock().unwrap_or_else(|p| p.into_inner()).stop = true;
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
        };
        for _ in 0..threads {
            scope.spawn(|| {
                let _bail = Bail {
                    state: &state,
                    room: &room,
                    ready: &ready,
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
