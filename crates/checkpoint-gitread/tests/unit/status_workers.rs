use super::*;
use crate::budget::Limits;
use crate::index::build::entry;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

fn budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}
fn entries() -> Vec<IndexEntry> {
    (0..4).map(|i| entry(&format!("file{i}"), i + 1)).collect()
}
fn refs(entries: &[IndexEntry]) -> Vec<&IndexEntry> {
    entries.iter().collect()
}
fn result(base: usize, chunk: &[&IndexEntry]) -> ScanResult {
    // Synthetic worker payloads are caller-owned fixtures. This helper tests
    // fixed container admission independently; production scan buffers have
    // their own admitted Buffer owners, tested separately below.
    let b = budget(0);
    Ok(Charged::new(
        (0..chunk.len())
            .map(|i| (base + i, WorktreeChangeKind::Modified))
            .collect(),
        b.reserve(0).unwrap(),
    ))
}

#[test]
fn worker_plan_clamps_requested_counts_and_has_no_empty_chunks() {
    for n in [0usize, 1, 2, 4095, 4096, 4097] {
        for selected in [0usize, 1, 2, 8, n, usize::MAX] {
            let plan = WorkerPlan::new(n, selected);
            assert!(plan.per > 0);
            let items: Vec<_> = (0..n).collect();
            let chunks: Vec<_> = items.chunks(plan.per).collect();
            assert_eq!(plan.workers, chunks.len());
            assert!(chunks.iter().all(|chunk| !chunk.is_empty()));
            assert!(plan.workers <= n);
            assert!(plan.workers <= selected.max(1));
            assert_eq!(
                chunks.into_iter().flatten().copied().collect::<Vec<_>>(),
                items
            );
        }
    }
    let plan = WorkerPlan::new(4097, 4096);
    assert_eq!((plan.per, plan.workers), (2, 2049));
    let maximal = WorkerPlan::new(usize::MAX, usize::MAX);
    assert_eq!((maximal.per, maximal.workers), (1, usize::MAX));
}

#[test]
fn fixed_container_layout_and_total_are_checked_without_allocating() {
    let expected = 2
        * (std::mem::size_of::<usize>()
            + std::mem::size_of::<std::thread::ScopedJoinHandle<'_, ScanResult>>()
            + std::mem::size_of::<ScanResult>()) as u64;
    assert_eq!(worker_storage_bytes::<usize>(2).unwrap(), expected);
    assert_eq!(
        worker_storage_bytes::<usize>(usize::MAX)
            .unwrap_err()
            .reason,
        Reason::BudgetMemory
    );
}

#[test]
fn nonrepresentable_container_request_is_fallible_not_a_panic() {
    let result = std::panic::catch_unwind(|| worker_vec::<u8>(usize::MAX));
    assert!(result.is_ok(), "worker container refusal must not panic");
    assert_eq!(result.unwrap().unwrap_err().reason, Reason::BudgetMemory);
}

#[test]
fn short_admission_reaches_no_root_opener_or_spawner() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = budget(worker_storage_bytes::<usize>(plan.workers).unwrap() - 1);
    let opened = Cell::new(0);
    let launched = Cell::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || {
            opened.set(opened.get() + 1);
            Ok(0usize)
        },
        |_, base, chunk| result(base, chunk),
        |_| {
            launched.set(launched.get() + 1);
            Ok(())
        },
    );
    assert_eq!(answer.unwrap_err().reason, Reason::BudgetMemory);
    assert_eq!((opened.get(), launched.get(), b.live()), (0, 0, 0));
}

#[test]
fn all_containers_are_charged_before_open_spawn_and_worker_use() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let charge = worker_storage_bytes::<usize>(plan.workers).unwrap();
    let b = budget(charge + 4 * std::mem::size_of::<(usize, WorktreeChangeKind)>() as u64);
    let opened = Cell::new(0);
    let launched = Cell::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || {
            assert_eq!(b.live(), charge);
            opened.set(opened.get() + 1);
            Ok(0usize)
        },
        |_, base, chunk| {
            assert_eq!(b.live(), charge);
            result(base, chunk)
        },
        |_| {
            assert_eq!(b.live(), charge);
            launched.set(launched.get() + 1);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(&*answer, &*result(0, &entries).unwrap());
    assert_eq!((opened.get(), launched.get()), (2, 2));
    assert_eq!(
        b.live(),
        4 * std::mem::size_of::<(usize, WorktreeChangeKind)>() as u64
    );
    drop(answer);
    assert_eq!(b.live(), 0);
}

#[test]
fn reverse_worker_completion_keeps_the_original_result_order() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = budget(
        worker_storage_bytes::<usize>(2).unwrap()
            + 4 * std::mem::size_of::<(usize, WorktreeChangeKind)>() as u64,
    );
    let next = Cell::new(0);
    let (tx, rx) = mpsc::channel();
    let rx = Mutex::new(rx);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || {
            let id = next.get();
            next.set(id + 1);
            Ok(id)
        },
        |id, base, chunk| {
            if id == 0 {
                rx.lock().unwrap().recv().unwrap();
            } else {
                tx.send(()).unwrap();
            }
            result(base, chunk)
        },
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(&*answer, &*result(0, &entries).unwrap());
    drop(answer);
    assert_eq!(b.live(), 0);
}

struct ChargedRoot<'a> {
    budget: &'a Budget,
    charge: u64,
    dropped: Arc<AtomicUsize>,
    held_until_drop: Arc<AtomicBool>,
}
impl Drop for ChargedRoot<'_> {
    fn drop(&mut self) {
        if self.budget.live() != self.charge {
            self.held_until_drop.store(false, Ordering::SeqCst);
        }
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn root_open_failure_closes_prepared_roots_and_starts_no_worker() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let charge = worker_storage_bytes::<ChargedRoot<'_>>(2).unwrap();
    let b = budget(charge);
    let dropped = Arc::new(AtomicUsize::new(0));
    let held = Arc::new(AtomicBool::new(true));
    let opened = Cell::new(0);
    let launched = Cell::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || {
            opened.set(opened.get() + 1);
            if opened.get() == 2 {
                return ct(Reason::Io, "injected root open failure");
            }
            Ok(ChargedRoot {
                budget: &b,
                charge,
                dropped: dropped.clone(),
                held_until_drop: held.clone(),
            })
        },
        |_, base, chunk| result(base, chunk),
        |_| {
            launched.set(launched.get() + 1);
            Ok(())
        },
    );
    assert_eq!(answer.unwrap_err().reason, Reason::Io);
    assert_eq!(
        (
            opened.get(),
            launched.get(),
            dropped.load(Ordering::SeqCst),
            b.live()
        ),
        (2, 0, 1, 0)
    );
    assert!(held.load(Ordering::SeqCst));
}

#[test]
fn partial_spawn_failure_joins_the_started_worker_with_charge_live() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let charge = worker_storage_bytes::<ChargedRoot<'_>>(2).unwrap();
    let b = budget(charge);
    let dropped = Arc::new(AtomicUsize::new(0));
    let held = Arc::new(AtomicBool::new(true));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let launched = Cell::new(0);
    let completed = AtomicUsize::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || {
            Ok(ChargedRoot {
                budget: &b,
                charge,
                dropped: dropped.clone(),
                held_until_drop: held.clone(),
            })
        },
        |root, base, chunk| {
            entered_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
            assert_eq!(b.live(), charge);
            let answer = result(base, chunk);
            drop(root);
            completed.fetch_add(1, Ordering::SeqCst);
            answer
        },
        |worker| {
            launched.set(launched.get() + 1);
            if worker == 1 {
                entered_rx.recv().unwrap();
                release_tx.send(()).unwrap();
                return Err(std::io::Error::other("injected spawn failure"));
            }
            Ok(())
        },
    );
    assert_eq!(answer.unwrap_err().reason, Reason::Io);
    assert_eq!(
        (
            launched.get(),
            completed.load(Ordering::SeqCst),
            dropped.load(Ordering::SeqCst),
            b.live()
        ),
        (2, 1, 2, 0)
    );
    assert!(held.load(Ordering::SeqCst));
}

#[test]
fn worker_error_still_joins_all_started_workers() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = budget(worker_storage_bytes::<usize>(2).unwrap());
    let completed = AtomicUsize::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || Ok(0usize),
        |_, base, chunk| {
            completed.fetch_add(1, Ordering::SeqCst);
            if base == 0 {
                ct(Reason::Io, "injected worker failure")
            } else {
                result(base, chunk)
            }
        },
        |_| Ok(()),
    );
    assert_eq!(answer.unwrap_err().reason, Reason::Io);
    assert_eq!(completed.load(Ordering::SeqCst), 2);
    assert_eq!(b.live(), 0);
}

#[test]
fn worker_panic_is_a_typed_refusal_after_all_joins() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = budget(worker_storage_bytes::<usize>(2).unwrap());
    let completed = AtomicUsize::new(0);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scan_workers_with(
            &entries,
            plan,
            &b,
            || Ok(0usize),
            |_, base, chunk| {
                completed.fetch_add(1, Ordering::SeqCst);
                assert_ne!(base, 0, "controlled worker panic");
                result(base, chunk)
            },
            |_| Ok(()),
        )
    }));
    assert!(
        caught.is_ok(),
        "a joined worker panic must not escape the scope"
    );
    assert_eq!(caught.unwrap().unwrap_err().reason, Reason::Unsupported);
    assert_eq!(completed.load(Ordering::SeqCst), 2);
    assert_eq!(b.live(), 0);
}

#[test]
// Scope itself preserves the launcher's panic payload while joining children.
// This checks simultaneous unwinding and charge lifetime, not whether the
// explicit handle guard alone prevents a second panic from escaping.
fn launcher_and_worker_panics_unwind_without_an_unjoined_child_panic() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let charge = worker_storage_bytes::<ChargedRoot<'_>>(2).unwrap();
    let b = budget(charge);
    let dropped = Arc::new(AtomicUsize::new(0));
    let held = Arc::new(AtomicBool::new(true));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scan_workers_with(
            &entries,
            plan,
            &b,
            || {
                Ok(ChargedRoot {
                    budget: &b,
                    charge,
                    dropped: dropped.clone(),
                    held_until_drop: held.clone(),
                })
            },
            |root, _, _| {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                drop(root);
                panic!("controlled worker panic during unwind");
            },
            |worker| {
                if worker == 1 {
                    entered_rx.recv().unwrap();
                    release_tx.send(()).unwrap();
                    panic!("controlled launcher panic");
                }
                Ok(())
            },
        )
    }));
    assert!(caught.is_err());
    let panic = caught.unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"controlled launcher panic")
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 2);
    assert!(held.load(Ordering::SeqCst));
    assert_eq!(b.live(), 0);
}

#[test]
fn expired_preparation_opens_or_spawns_nothing() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = Budget::new(&Limits {
        time: std::time::Duration::ZERO,
        ..Limits::default()
    });
    let opened = Cell::new(0);
    let launched = Cell::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || {
            opened.set(opened.get() + 1);
            Ok(0usize)
        },
        |_, base, chunk| result(base, chunk),
        |_| {
            launched.set(launched.get() + 1);
            Ok(())
        },
    );
    assert_eq!(answer.unwrap_err().reason, Reason::BudgetTime);
    assert_eq!((opened.get(), launched.get(), b.live()), (0, 0, 0));
}

#[test]
fn preparation_deadline_stops_opening_before_launch() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = Budget::new(&Limits {
        time: std::time::Duration::from_millis(250),
        ..Limits::default()
    });
    let opened = Cell::new(0);
    let launched = Cell::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || {
            opened.set(opened.get() + 1);
            std::thread::sleep(std::time::Duration::from_millis(300));
            Ok(0usize)
        },
        |_, base, chunk| result(base, chunk),
        |_| {
            launched.set(launched.get() + 1);
            Ok(())
        },
    );
    assert_eq!(answer.unwrap_err().reason, Reason::BudgetTime);
    assert_eq!((opened.get(), launched.get(), b.live()), (1, 0, 0));
}

#[test]
fn launch_deadline_joins_the_first_worker_before_refusing() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = Budget::new(&Limits {
        time: std::time::Duration::from_millis(250),
        ..Limits::default()
    });
    let launched = Cell::new(0);
    let completed = AtomicUsize::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || Ok(0usize),
        |_, base, chunk| {
            completed.fetch_add(1, Ordering::SeqCst);
            result(base, chunk)
        },
        |_| {
            launched.set(launched.get() + 1);
            std::thread::sleep(std::time::Duration::from_millis(300));
            Ok(())
        },
    );
    assert_eq!(answer.unwrap_err().reason, Reason::BudgetTime);
    assert_eq!(
        (launched.get(), completed.load(Ordering::SeqCst), b.live()),
        (1, 1, 0)
    );
}

#[test]
fn worker_payload_admission_failure_still_joins_and_releases_all_storage() {
    let entries = entries();
    let entries = refs(&entries);
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = budget(worker_storage_bytes::<usize>(2).unwrap());
    let finished = AtomicUsize::new(0);
    let answer = scan_workers_with(
        &entries,
        plan,
        &b,
        || Ok(0usize),
        |_, base, _| {
            let mut rows = Buffer::new(&b);
            let result = rows.push((base, WorktreeChangeKind::Modified));
            finished.fetch_add(1, Ordering::SeqCst);
            result?;
            Ok(rows.finish())
        },
        |_| Ok(()),
    );
    assert_eq!(finished.load(Ordering::SeqCst), 2);
    assert_eq!(answer.unwrap_err().reason, Reason::BudgetMemory);
    assert_eq!(b.live(), 0);
}
