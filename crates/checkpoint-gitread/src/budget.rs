//! Per-call deadlines and a repository-owned managed-payload account.
//! Retained storage keeps its original admission after a call or repository ends.
//! Checked refusals return a typed reason rather than a partial answer.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::error::{ct, Reason, Result};

/// The caps of one reader. The defaults are generous for ordinary
/// repositories and finite for hostile ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Wall-clock budget of one public call. A duration outside the monotonic
    /// clock's representable range refuses with `BudgetTime` at its first check.
    pub time: Duration,
    /// Maximum simultaneously admitted managed payload for this repository,
    /// including retained results and caches. Bucket/node overhead, backend
    /// buffers, diagnostics, runtime and allocator bookkeeping are excluded;
    /// see the README. This is not a whole-heap or process/RSS limit.
    pub memory: u64,
    /// Largest single inflated object (bytes).
    pub max_object: u64,
    /// Largest index file (bytes).
    pub max_index: u64,
    /// Largest pack index file (bytes).
    pub max_pack_idx: u64,
    /// Most commits one reachability query may visit.
    pub max_commits: u64,
    /// Most index entries.
    pub max_index_entries: u64,
    /// Most refs.
    pub max_refs: u64,
    /// Most untracked or listed work-tree entries.
    pub max_listed: u64,
    /// Longest delta chain followed (git itself never writes more than 4095).
    pub max_delta_depth: u32,
    /// Threads for the work-tree stat and hash pass. 0 = pick (at most 8).
    pub threads: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    fn budget(memory: u64) -> Budget {
        Budget::new(&Limits {
            memory,
            ..Limits::default()
        })
    }

    #[test]
    fn exact_limit_refusal_and_release() {
        let b = budget(8);
        let a = b.reserve(3).unwrap();
        let c = b.reserve(5).unwrap();
        assert_eq!(b.live(), 8);
        assert_eq!(b.reserve(1).unwrap_err().reason, Reason::BudgetMemory);
        assert_eq!(b.live(), 8, "failed admission cannot change the counter");
        drop(a);
        let d = b.reserve(3).unwrap();
        drop((c, d));
        assert_eq!(b.live(), 0);
    }

    #[test]
    fn zero_budget_accepts_only_zero() {
        let b = budget(0);
        let _zero = b.reserve(0).unwrap();
        assert_eq!(b.reserve(1).unwrap_err().reason, Reason::BudgetMemory);
        assert_eq!(b.live(), 0);
    }

    #[test]
    fn u64_boundary_does_not_wrap_or_mutate_on_refusal() {
        let b = budget(u64::MAX);
        let a = b.reserve(u64::MAX - 1).unwrap();
        assert_eq!(b.reserve(2).unwrap_err().reason, Reason::BudgetMemory);
        assert_eq!(b.live(), u64::MAX - 1);
        let c = b.reserve(1).unwrap();
        assert_eq!(b.reserve(1).unwrap_err().reason, Reason::BudgetMemory);
        assert_eq!(b.live(), u64::MAX);
        drop((a, c));
        assert_eq!(b.live(), 0);
    }

    #[test]
    fn holds_and_reservations_share_headroom() {
        let b = budget(16);
        b.hold(12).unwrap();
        assert_eq!(b.hold(5).unwrap_err().reason, Reason::BudgetMemory);
        let a = b.reserve(4).unwrap();
        assert_eq!(b.live(), 16);
        b.release(12);
        assert_eq!(b.live(), 4);
        drop(a);
        assert_eq!(b.live(), 0);
    }

    #[test]
    fn guards_release_when_a_later_reservation_fails() {
        let b = budget(10);
        let operation = || -> Result<()> {
            let _a = b.reserve(8)?;
            let _c = b.reserve(3)?;
            Ok(())
        };
        assert_eq!(operation().unwrap_err().reason, Reason::BudgetMemory);
        assert_eq!(b.live(), 0);
        assert!(b.reserve(10).is_ok());
    }

    #[test]
    fn concurrent_admission_is_exact_and_reusable() {
        // Keep every successful guard live until the parent has observed the
        // simultaneous boundary. Repeating also checks reuse after release.
        let b = budget(128);
        for _ in 0..3 {
            let acquired = Barrier::new(17);
            let release = Barrier::new(17);
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..16)
                    .map(|_| {
                        scope.spawn(|| {
                            let reservation = b.reserve(32);
                            acquired.wait();
                            release.wait();
                            match reservation {
                                Ok(guard) => {
                                    drop(guard);
                                    true
                                }
                                Err(e) => {
                                    assert_eq!(e.reason, Reason::BudgetMemory);
                                    false
                                }
                            }
                        })
                    })
                    .collect();
                acquired.wait();
                assert_eq!(b.live(), 128);
                release.wait();
                assert_eq!(
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap())
                        .filter(|ok| *ok)
                        .count(),
                    4
                );
            });
            assert_eq!(b.live(), 0);
        }
    }
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            time: Duration::from_secs(300),
            memory: 2 << 30,
            max_object: 256 << 20,
            max_index: 1 << 30,
            max_pack_idx: 1 << 30,
            max_commits: 10_000_000,
            max_index_entries: 10_000_000,
            max_refs: 1_000_000,
            max_listed: 10_000_000,
            max_delta_depth: 4096,
            threads: 0,
        }
    }
}

/// The running budget of one call. Shared by reference across the threads
/// of the work-tree pass, hence atomics.
#[derive(Debug)]
pub(crate) struct Budget {
    pub limits: Limits,
    deadline: Option<Instant>,
    allocations: Arc<CallAllocations>,
}

#[derive(Debug)]
pub(crate) struct MemoryAccount {
    limit: u64,
    live: AtomicU64,
}

/// Conservative temporary admissions made with `hold` belong to this call.
/// This group never transfers into retained results or caches. Individual
/// reservations follow escaped storage owners instead.
#[derive(Debug)]
pub(crate) struct CallAllocations {
    account: Arc<MemoryAccount>,
    held: AtomicU64,
}

impl Drop for CallAllocations {
    fn drop(&mut self) {
        self.account
            .live
            .fetch_sub(*self.held.get_mut(), Ordering::Relaxed);
    }
}

/// Memory held against the budget until dropped.
#[derive(Debug)]
pub(crate) struct Reservation {
    account: Arc<MemoryAccount>,
    bytes: u64,
}

impl Reservation {
    pub(crate) fn account(&self) -> Arc<MemoryAccount> {
        Arc::clone(&self.account)
    }
    pub(crate) fn new(account: Arc<MemoryAccount>, bytes: u64) -> Result<Self> {
        Budget::admit(&account, bytes)?;
        Ok(Self { account, bytes })
    }
    pub(crate) fn extend(&mut self, bytes: u64) -> Result<()> {
        let total = self.bytes.checked_add(bytes).ok_or_else(|| {
            crate::CannotTell::new(Reason::BudgetSize, "owner allocation size overflow")
        })?;
        Budget::admit(&self.account, bytes)?;
        self.bytes = total;
        Ok(())
    }

    pub(crate) fn merge(&mut self, mut other: Self) {
        assert!(
            Arc::ptr_eq(&self.account, &other.account),
            "one repository account per owner"
        );
        self.bytes = self
            .bytes
            .checked_add(other.bytes)
            .expect("admitted sum fits account");
        other.bytes = 0;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.account.live.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl Budget {
    pub fn new(limits: &Limits) -> Budget {
        Self::with_account(
            limits,
            Arc::new(MemoryAccount {
                limit: limits.memory,
                live: AtomicU64::new(0),
            }),
        )
    }

    pub(crate) fn with_account(limits: &Limits, account: Arc<MemoryAccount>) -> Budget {
        Budget {
            limits: *limits,
            deadline: Instant::now().checked_add(limits.time),
            allocations: Arc::new(CallAllocations {
                account,
                held: AtomicU64::new(0),
            }),
        }
    }

    pub(crate) fn account(&self) -> Arc<MemoryAccount> {
        Arc::clone(&self.allocations.account)
    }

    pub(crate) fn output(&self) -> crate::retained::Output {
        crate::retained::Output::new(self.account())
    }

    pub(crate) fn text(&self, parts: &[&str]) -> Result<crate::retained::Charged<String>> {
        let count = parts
            .iter()
            .try_fold(0usize, |n, part| n.checked_add(part.len()))
            .ok_or_else(|| crate::CannotTell::new(Reason::BudgetSize, "text size overflow"))?;
        let memory = self.reserve(count as u64)?;
        let mut text = String::new();
        text.try_reserve_exact(count)
            .map_err(|_| crate::CannotTell::new(Reason::BudgetMemory, "allocate reader text"))?;
        for part in parts {
            text.push_str(part);
        }
        Ok(crate::retained::Charged::new(text, memory))
    }

    /// Fail when the time is up. Cheap enough to call per object or per
    /// chunk; callers in tight loops call it every few hundred iterations.
    pub fn tick(&self) -> Result<()> {
        let Some(deadline) = self.deadline else {
            return ct(
                Reason::BudgetTime,
                "the time budget exceeds the monotonic clock's supported range",
            );
        };
        if Instant::now() >= deadline {
            return ct(
                Reason::BudgetTime,
                format!("the {:?} time budget ran out", self.limits.time),
            );
        }
        Ok(())
    }

    fn add(&self, bytes: u64) -> Result<()> {
        Self::admit(&self.allocations.account, bytes)
    }

    pub(crate) fn admit(account: &Arc<MemoryAccount>, bytes: u64) -> Result<()> {
        let mut live = account.live.load(Ordering::Relaxed);
        loop {
            let Some(next) = live.checked_add(bytes).filter(|n| *n <= account.limit) else {
                return ct(
                    Reason::BudgetMemory,
                    "the repository managed-payload memory budget ran out",
                );
            };
            match account.live.compare_exchange_weak(
                live,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => live = actual,
            }
        }
    }

    /// Hold `bytes` until the guard is dropped.
    pub fn reserve(&self, bytes: u64) -> Result<Reservation> {
        self.add(bytes)?;
        Ok(Reservation {
            account: self.account(),
            bytes,
        })
    }

    /// Hold `bytes` for the rest of the call.
    pub fn hold(&self, bytes: u64) -> Result<()> {
        self.add(bytes)?;
        self.allocations.held.fetch_add(bytes, Ordering::Relaxed);
        Ok(())
    }

    /// Release bytes taken with [`Budget::hold`].
    #[cfg(test)]
    pub fn release(&self, bytes: u64) {
        self.allocations.held.fetch_sub(bytes, Ordering::Relaxed);
        self.allocations
            .account
            .live
            .fetch_sub(bytes, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn live(&self) -> u64 {
        self.allocations.account.live.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[test]
    fn unrepresentable_deadline_refuses_instead_of_panicking_or_disabling_checks() {
        assert!(Instant::now().checked_add(Duration::MAX).is_none());
        let limits = Limits {
            time: Duration::MAX,
            ..Limits::default()
        };
        let budget = std::panic::catch_unwind(|| Budget::new(&limits))
            .expect("an unsupported deadline must not panic");
        let error = budget.tick().unwrap_err();
        assert_eq!(error.reason, Reason::BudgetTime);
        assert!(error.detail.contains("supported range"));
        assert_eq!(budget.live(), 0);
    }

    #[test]
    fn ordinary_and_zero_deadlines_keep_their_existing_meaning() {
        assert!(Budget::new(&Limits::default()).tick().is_ok());
        let budget = Budget::new(&Limits {
            time: Duration::ZERO,
            ..Limits::default()
        });
        let error = budget.tick().unwrap_err();
        assert_eq!(error.reason, Reason::BudgetTime);
        assert!(error.detail.contains("ran out"));
    }
}
