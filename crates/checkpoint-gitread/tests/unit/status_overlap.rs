use super::*;
use crate::budget::Limits;
use crate::index::build::entry;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

fn budget() -> Budget {
    Budget::new(&Limits::default())
}

fn entries(n: usize) -> Vec<IndexEntry> {
    (0..n).map(|i| entry(&format!("file{i:05}"), 1)).collect()
}

fn row(b: &Budget, base: usize) -> ScanResult {
    let mut out = Buffer::new(b);
    out.push((base, WorktreeChangeKind::Modified))?;
    Ok(out.finish())
}

struct Active<'a>(&'a AtomicUsize);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn wait_for_release(release: &(Mutex<bool>, Condvar)) {
    let (lock, wake) = release;
    let ready = lock.lock().unwrap();
    let (ready, _) = wake
        .wait_timeout_while(ready, Duration::from_secs(2), |ready| !*ready)
        .unwrap();
    assert!(*ready, "caller callback did not overlap its scan workers");
}

fn release_workers(release: &(Mutex<bool>, Condvar)) {
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
}

#[test]
fn actual_status_scheduler_overlaps_caller_with_selected_minus_one_workers() {
    let owned = entries(4096);
    let entries: Vec<_> = owned.iter().collect();
    let caller = std::thread::current().id();
    for selected in [2, 8] {
        let b = budget();
        let plan = status_overlap_plan(entries.len(), selected).unwrap();
        assert_eq!(plan.workers, selected - 1);
        let active = AtomicUsize::new(0);
        let high = AtomicUsize::new(0);
        let opened = Cell::new(0);
        let called = Cell::new(false);
        let release = (Mutex::new(false), Condvar::new());
        let (ready, started) = mpsc::channel();
        let (answer, rows) = status_scan_during_with(
            &entries,
            selected,
            &b,
            || {
                opened.set(opened.get() + 1);
                Ok(0usize)
            },
            |_, base, _| {
                assert_ne!(std::thread::current().id(), caller);
                let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                high.fetch_max(n, Ordering::SeqCst);
                let _active = Active(&active);
                ready.send(base).unwrap();
                wait_for_release(&release);
                row(&b, base)
            },
            || {
                assert_eq!(std::thread::current().id(), caller);
                called.set(true); // Cell deliberately keeps this caller-only.
                for _ in 0..plan.workers {
                    started.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                assert_eq!(active.load(Ordering::SeqCst), plan.workers);
                release_workers(&release);
                Ok(73)
            },
        )
        .unwrap();
        assert!(called.get());
        assert_eq!(answer, 73);
        assert_eq!(opened.get(), plan.workers);
        assert_eq!(high.load(Ordering::SeqCst), plan.workers);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(
            rows.iter().map(|r| r.0).collect::<Vec<_>>(),
            entries
                .chunks(plan.per)
                .enumerate()
                .map(|(i, _)| i * plan.per)
                .collect::<Vec<_>>()
        );
        drop(rows);
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn serial_and_small_status_schedules_run_caller_before_scan_on_same_thread() {
    let caller = std::thread::current().id();
    for (n, selected) in [(4096, 1), (4095, 8), (0, 8)] {
        let owned = entries(n);
        let entries: Vec<_> = owned.iter().collect();
        let b = budget();
        let phase = AtomicUsize::new(0);
        assert!(status_overlap_plan(n, selected).is_none());
        let (_, rows) = status_scan_during_with(
            &entries,
            selected,
            &b,
            || Ok(0usize),
            |_, base, _| {
                assert_eq!(std::thread::current().id(), caller);
                assert_eq!(phase.swap(2, Ordering::SeqCst), 1);
                row(&b, base)
            },
            || {
                assert_eq!(std::thread::current().id(), caller);
                assert_eq!(phase.swap(1, Ordering::SeqCst), 0);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(phase.load(Ordering::SeqCst), 2);
        drop(rows);
        assert_eq!(b.live(), 0);

        let opened = Cell::new(0);
        let error = status_scan_during_with(
            &entries,
            selected,
            &b,
            || {
                opened.set(opened.get() + 1);
                Ok(0usize)
            },
            |_, base, _| row(&b, base),
            || {
                Err::<(), _>(crate::CannotTell::new(
                    Reason::CorruptObject,
                    "staged refusal",
                ))
            },
        )
        .unwrap_err();
        assert_eq!(error.reason, Reason::CorruptObject);
        assert_eq!(opened.get(), 0);
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn staged_refusal_and_panic_join_every_worker_before_return_or_unwind() {
    let owned = entries(4);
    let entries: Vec<_> = owned.iter().collect();
    let plan = WorkerPlan::new(entries.len(), 2);
    for panic in [false, true] {
        let b = budget();
        let charge = worker_storage_bytes::<usize>(plan.workers).unwrap();
        let active = AtomicUsize::new(0);
        let finished = AtomicUsize::new(0);
        let released_early = AtomicBool::new(false);
        let release = (Mutex::new(false), Condvar::new());
        let (ready, started) = mpsc::channel();
        let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scan_workers_during_with(
                &entries,
                plan,
                &b,
                || Ok(0usize),
                |_, _, _| {
                    active.fetch_add(1, Ordering::SeqCst);
                    let _active = Active(&active);
                    ready.send(()).unwrap();
                    wait_for_release(&release);
                    std::thread::sleep(Duration::from_millis(2));
                    if b.live() < charge {
                        released_early.store(true, Ordering::SeqCst);
                    }
                    finished.fetch_add(1, Ordering::SeqCst);
                    ct(Reason::MissingObject, "scan refusal")
                },
                |_| Ok(()),
                || -> Result<()> {
                    for _ in 0..plan.workers {
                        started.recv_timeout(Duration::from_secs(2)).unwrap();
                    }
                    release_workers(&release);
                    assert!(!panic, "injected caller panic");
                    ct(Reason::CorruptObject, "staged refusal")
                },
            )
        }));
        if panic {
            assert!(answer.is_err());
        } else {
            assert_eq!(answer.unwrap().unwrap_err().reason, Reason::CorruptObject);
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(finished.load(Ordering::SeqCst), plan.workers);
        assert!(!released_early.load(Ordering::SeqCst));
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn preparation_and_spawn_failures_cleanup_then_preserve_staged_priority() {
    let owned = entries(4);
    let entries: Vec<_> = owned.iter().collect();
    let plan = WorkerPlan::new(entries.len(), 2);
    let b = Budget::new(&Limits {
        memory: worker_storage_bytes::<usize>(plan.workers).unwrap() - 1,
        ..Limits::default()
    });
    let opened = Cell::new(0);
    let answer = scan_workers_during_with(
        &entries,
        plan,
        &b,
        || {
            opened.set(opened.get() + 1);
            Ok(0usize)
        },
        |_, base, _| row(&b, base),
        |_| Ok(()),
        || -> Result<()> {
            assert_eq!(b.live(), 0);
            ct(Reason::CorruptObject, "staged beats container admission")
        },
    );
    assert_eq!(answer.unwrap_err().reason, Reason::CorruptObject);
    assert_eq!(opened.get(), 0);

    struct Root(Arc<AtomicUsize>);
    impl Drop for Root {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let b = budget();
    let roots = Arc::new(AtomicUsize::new(0));
    let opened = Cell::new(0);
    let answer = scan_workers_during_with(
        &entries,
        plan,
        &b,
        || {
            opened.set(opened.get() + 1);
            if opened.get() == 2 {
                return ct(Reason::Io, "open second root");
            }
            roots.fetch_add(1, Ordering::SeqCst);
            Ok(Root(Arc::clone(&roots)))
        },
        |_, base, _| row(&b, base),
        |_| Ok(()),
        || {
            assert_eq!(roots.load(Ordering::SeqCst), 0);
            assert_eq!(b.live(), 0);
            Ok(())
        },
    );
    assert_eq!(answer.unwrap_err().reason, Reason::Io);

    for staged_error in [false, true] {
        let b = budget();
        let active = AtomicUsize::new(0);
        let (ready, started) = mpsc::channel();
        let release = (Mutex::new(false), Condvar::new());
        let answer = scan_workers_during_with(
            &entries,
            plan,
            &b,
            || Ok(0usize),
            |_, _, _| {
                active.fetch_add(1, Ordering::SeqCst);
                let _active = Active(&active);
                ready.send(()).unwrap();
                wait_for_release(&release);
                ct(Reason::MissingObject, "scan chunk error")
            },
            |i| {
                if i == 1 {
                    Err(std::io::Error::other("spawn failure"))
                } else {
                    Ok(())
                }
            },
            || {
                started.recv_timeout(Duration::from_secs(2)).unwrap();
                release_workers(&release);
                if staged_error {
                    ct(Reason::CorruptObject, "staged beats spawn and chunk")
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(
            answer.unwrap_err().reason,
            if staged_error {
                Reason::CorruptObject
            } else {
                Reason::Io
            }
        );
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn moved_status_preparation_preserves_flag_overlaps_and_releases_partial_storage() {
    let mut records = Vec::new();
    for stage in 0..4 {
        for mode in 0..2 {
            for flags in 0..8 {
                let mut e = entry(&format!("s{stage}-m{mode}-f{flags}"), 1);
                e.stage = stage;
                e.mode = if mode == 0 { MODE_FILE } else { MODE_GITLINK };
                e.skip_worktree = flags & 1 != 0;
                e.assume_unchanged = flags & 2 != 0;
                e.intent_to_add = flags & 4 != 0;
                records.push(e);
            }
        }
    }
    let idx = Index {
        version: 2,
        entries: records,
        file_mtime: None,
    };
    let b = budget();
    let (prepared, refs) = prepare_status(&idx, &b).unwrap();
    assert_eq!(prepared.tracked, 64);
    assert_eq!(
        prepared.gitlinks,
        (0..8)
            .map(|f| format!("s0-m1-f{f}").into_bytes())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        prepared.hidden,
        [1, 2, 3, 5, 6, 7].map(|f| format!("s0-m0-f{f}").into_bytes())
    );
    assert_eq!(
        prepared.intent_to_add,
        [4, 5, 6, 7].map(|f| format!("s0-m0-f{f}").into_bytes())
    );
    assert_eq!(
        refs.iter().map(|e| e.path.as_slice()).collect::<Vec<_>>(),
        [b"s0-m0-f0"]
    );
    drop(prepared);
    assert_eq!(b.live(), (4 * std::mem::size_of::<&IndexEntry>()) as u64);
    drop(refs);
    assert_eq!(b.live(), 0);
    let metadata = (18 * std::mem::size_of::<Vec<u8>>()) as u64;
    for memory in [
        1,
        metadata + (4 * std::mem::size_of::<&IndexEntry>()) as u64,
    ] {
        let b = Budget::new(&Limits {
            memory,
            ..Limits::default()
        });
        assert_eq!(
            prepare_status(&idx, &b).err().unwrap().reason,
            Reason::BudgetMemory
        );
        assert_eq!(b.live(), 0);
    }
}
