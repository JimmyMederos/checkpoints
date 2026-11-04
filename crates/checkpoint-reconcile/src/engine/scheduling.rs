//! Bounded scheduling shared by effect consumers.

use std::sync::atomic::Ordering;

// ---------------------------------------------------------------------------
// Bounded write pool — std threads only (docs/DEPENDENCY_POLICY.md)
// ---------------------------------------------------------------------------

/// Upper bound on writer threads: file writes are syscall- and
/// page-cache-bound, so more than a handful of threads only buys contention
/// and open descriptors.
const MAX_WRITE_THREADS: usize = 8;

/// Batches smaller than this run inline: spawning is not free.
const MIN_PARALLEL_ITEMS: usize = 8;

/// The default writer-pool size for this machine: its parallelism, capped.
pub fn default_write_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, MAX_WRITE_THREADS)
}

/// True when a pause or crash seam is armed in this process. The seams name
/// one boundary in a strictly sequential effect stream ("the Nth
/// `restore:mid-write`", "pause before THE file publish"), so an armed
/// process always runs the sequential path — an interleaving harness must
/// see exactly the order it declared.
pub(crate) fn seams_armed() -> bool {
    std::env::var("CHECKPOINT_ALLOW_PAUSE_POINTS").as_deref() == Ok("1")
        || std::env::var("CHECKPOINT_ALLOW_CRASH_POINTS").as_deref() == Ok("1")
}

/// Run `work` over `items` with up to `max_threads` scoped OS threads,
/// claiming items in INDEX ORDER, and return one slot per item.
///
/// `work` returns `(result, failed)`. The slots obey the sequential
/// stop-on-first-failure contract: every item before the lowest-indexed
/// failure holds its result, the failing item holds its result, and every
/// item AFTER it is `None` (never started, or started by a racing worker
/// whose result is discarded). The outcome is therefore a deterministic
/// function of the inputs, independent of scheduling. With one thread (or
/// a tiny batch, or an armed seam) the items simply run inline in order.
pub(crate) fn run_pool<T, R>(
    items: &[T],
    max_threads: usize,
    work: impl Fn(&T) -> (R, bool) + Sync,
) -> Vec<Option<R>>
where
    T: Sync,
    R: Send,
{
    use std::sync::atomic::AtomicUsize;

    let threads = if items.len() < MIN_PARALLEL_ITEMS || seams_armed() {
        1
    } else {
        max_threads.clamp(1, MAX_WRITE_THREADS).min(items.len())
    };
    let mut slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    if threads <= 1 {
        for (slot, item) in slots.iter_mut().zip(items) {
            let (result, failed) = work(item);
            *slot = Some(result);
            if failed {
                break;
            }
        }
        return slots;
    }

    let next = AtomicUsize::new(0);
    let first_failure = AtomicUsize::new(usize::MAX);
    let produced: Vec<Vec<(usize, R)>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let position = next.fetch_add(1, Ordering::Relaxed);
                        // Claims are monotonic and `first_failure` only
                        // falls, so skipping here can never skip an item
                        // the sequential order would have run.
                        if position >= items.len()
                            || position > first_failure.load(Ordering::Relaxed)
                        {
                            break;
                        }
                        let (result, failed) = work(&items[position]);
                        if failed {
                            first_failure.fetch_min(position, Ordering::Relaxed);
                        }
                        mine.push((position, result));
                    }
                    mine
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    let cutoff = first_failure.load(Ordering::Relaxed);
    for (position, result) in produced.into_iter().flatten() {
        if position <= cutoff {
            slots[position] = Some(result);
        }
    }
    slots
}

/// Order-preserving parallel map over `items` with a bounded pool of scoped
/// OS threads (no failure semantics: every item runs). Results come back in
/// input order regardless of scheduling.
pub fn parallel_map<T, R>(items: &[T], max_threads: usize, work: impl Fn(&T) -> R + Sync) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    run_pool(items, max_threads, |item| (work(item), false))
        .into_iter()
        .map(|slot| slot.expect("run_pool fills every slot when nothing fails"))
        .collect()
}

#[cfg(test)]
mod pool_tests {
    use super::{parallel_map, run_pool};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn results_come_back_in_input_order() {
        let items: Vec<u64> = (0..500).collect();
        let doubled = parallel_map(&items, 8, |n| n * 2);
        assert_eq!(doubled, items.iter().map(|n| n * 2).collect::<Vec<_>>());
    }

    #[test]
    fn failure_cutoff_is_the_sequential_stop_point_whatever_the_schedule() {
        let items: Vec<usize> = (0..200).collect();
        for _ in 0..20 {
            // Items 60 and 130 fail; 60 is the sequential stop point.
            let slots = run_pool(&items, 8, |&n| (n, n == 60 || n == 130));
            for (n, slot) in slots.iter().enumerate() {
                match n.cmp(&60) {
                    std::cmp::Ordering::Greater => assert!(slot.is_none(), "item {n} after stop"),
                    _ => assert_eq!(*slot, Some(n), "item {n} at or before the stop"),
                }
            }
        }
    }

    #[test]
    fn one_thread_runs_inline_in_order_and_stops_at_the_first_failure() {
        let seen = AtomicUsize::new(0);
        let items: Vec<usize> = (0..50).collect();
        let slots = run_pool(&items, 1, |&n| {
            assert_eq!(seen.fetch_add(1, Ordering::SeqCst), n, "out of order");
            (n, n == 10)
        });
        assert_eq!(seen.load(Ordering::SeqCst), 11);
        assert!(slots[11..].iter().all(Option::is_none));
    }
}
