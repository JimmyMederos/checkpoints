//! A bounded pool of threads for a walk of a tree: each job may add more.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

struct Queue<J> {
    jobs: Vec<J>,
    running: usize,
}

struct Pool<'a, J> {
    queue: Mutex<Queue<J>>,
    wake: Condvar,
    run: &'a (dyn Fn(J) -> Vec<J> + Sync),
}

/// A worker that panicked already fails the walk (the scope passes the panic
/// on); the data a lock guards is whole between any two statements.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Run `first`, and every job a job answers with, on `workers` threads (this
/// one included) until none is left.
pub(super) fn drain<J: Send>(workers: usize, first: J, run: &(dyn Fn(J) -> Vec<J> + Sync)) {
    let pool = Pool {
        queue: Mutex::new(Queue {
            jobs: vec![first],
            running: 0,
        }),
        wake: Condvar::new(),
        run,
    };
    std::thread::scope(|scope| {
        for _ in 1..workers {
            // Fewer threads, if the system has no more to give, is slower
            // and not wrong: this one works too.
            let _ = std::thread::Builder::new().spawn_scoped(scope, || pool.work());
        }
        pool.work();
    });
}

impl<J: Send> Pool<'_, J> {
    fn work(&self) {
        /// Counts a job out even when it panics, so no other thread waits for
        /// its children for ever.
        struct Running<'p, 'a, J>(&'p Pool<'a, J>);
        impl<J> Drop for Running<'_, '_, J> {
            fn drop(&mut self) {
                lock(&self.0.queue).running -= 1;
                self.0.wake.notify_all();
            }
        }
        loop {
            let job = {
                let mut queue = lock(&self.queue);
                loop {
                    // Last in, first out: few directories are open at a time.
                    if let Some(job) = queue.jobs.pop() {
                        queue.running += 1;
                        break job;
                    }
                    if queue.running == 0 {
                        return;
                    }
                    queue = self
                        .wake
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            let _running = Running(self);
            let more = (self.run)(job);
            if !more.is_empty() {
                lock(&self.queue).jobs.extend(more);
            }
        }
    }
}
