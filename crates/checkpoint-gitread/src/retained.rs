//! Immutable ownership of results whose allocation account must outlive a call.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use crate::budget::{MemoryAccount, Reservation};

// Rust drops fields in declaration order: storage must disappear before its
// allocation group can release its charge. Aliases share this entire owner.
struct Owner<T> {
    storage: T,
    _allocations: Reservation,
}

/// An immutable reader result. Cloning this handle aliases the same storage
/// and does not make a deep copy or consume another payload charge. Its final
/// owner releases the charge, even after the repository has been dropped or
/// when the final owner is dropped on another thread.
///
/// Borrowed fields and methods expose ordinary Rust data. Explicitly copying
/// that data (for example `answer.entries.clone()`) creates caller-owned memory
/// outside the reader's account. This handle provides no mutable access or
/// storage extraction operation.
pub struct Retained<T>(Arc<Owner<T>>);

impl<T> Retained<T> {
    pub(crate) fn output(&self) -> Output {
        Output::new(self.0._allocations.account())
    }
    pub(crate) fn new(storage: T, allocations: Reservation) -> Self {
        Self(Arc::new(Owner {
            storage,
            _allocations: allocations,
        }))
    }
}

impl<T> Clone for Retained<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Deref for Retained<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0.storage
    }
}

impl<T: fmt::Debug> fmt::Debug for Retained<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(f)
    }
}

impl<T: PartialEq> PartialEq for Retained<T> {
    fn eq(&self, other: &Self) -> bool {
        self.deref() == other.deref()
    }
}
impl<T: Eq> Eq for Retained<T> {}

/// One individually admitted allocation. Kept internal so a caller cannot
/// detach storage from its admission. Field order enforces last-drop release.
#[derive(Debug)]
pub(crate) struct Charged<T> {
    storage: T,
    _memory: crate::budget::Reservation,
}

impl<T> Charged<T> {
    pub(crate) fn new(storage: T, memory: crate::budget::Reservation) -> Self {
        Self {
            storage,
            _memory: memory,
        }
    }
}

impl<T> Deref for Charged<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.storage
    }
}

/// Admissions for one result's own storage, never a whole query's temporaries.
/// Declare before the output's builders so error paths also free storage first.
pub(crate) struct Output {
    memory: Reservation,
}

impl Output {
    pub(crate) fn new(account: Arc<MemoryAccount>) -> Self {
        Self {
            memory: Reservation::new(account, 0).expect("zero-byte admission"),
        }
    }
    pub(crate) fn admit(&mut self, bytes: u64) -> crate::Result<()> {
        self.memory.extend(bytes)
    }
    pub(crate) fn vec<T>(&mut self, count: usize) -> crate::Result<Vec<T>> {
        let bytes = std::alloc::Layout::array::<T>(count)
            .ok()
            .and_then(|v| u64::try_from(v.size()).ok())
            .ok_or_else(|| {
                crate::CannotTell::new(
                    crate::Reason::BudgetSize,
                    "result vector layout is not representable",
                )
            })?;
        self.admit(bytes)?;
        let mut out = Vec::new();
        out.try_reserve_exact(count).map_err(|_| {
            crate::CannotTell::new(crate::Reason::BudgetMemory, "allocate reader result")
        })?;
        Ok(out)
    }
    pub(crate) fn bytes(&mut self, source: &[u8]) -> crate::Result<Vec<u8>> {
        let mut out = self.vec(source.len())?;
        out.extend_from_slice(source);
        Ok(out)
    }
    pub(crate) fn string(&mut self, source: &str) -> crate::Result<String> {
        let bytes = self.bytes(source.as_bytes())?;
        // Source is already UTF-8 and this conversion reuses the same allocation.
        Ok(String::from_utf8(bytes).expect("copy of UTF-8 source"))
    }
    pub(crate) fn lossy(&mut self, source: &[u8]) -> crate::Result<String> {
        fn pieces(mut source: &[u8], mut put: impl FnMut(&[u8])) {
            loop {
                match std::str::from_utf8(source) {
                    Ok(text) => {
                        put(text.as_bytes());
                        break;
                    }
                    Err(error) => {
                        let valid = error.valid_up_to();
                        put(&source[..valid]);
                        put("�".as_bytes());
                        match error.error_len() {
                            Some(n) => source = &source[valid + n..],
                            None => break,
                        }
                    }
                }
            }
        }
        let mut count = Some(0usize);
        pieces(source, |part| {
            count = count.and_then(|n| n.checked_add(part.len()))
        });
        let count = count.ok_or_else(|| {
            crate::CannotTell::new(crate::Reason::BudgetSize, "decoded text size overflow")
        })?;
        let mut storage = self.vec(count)?;
        pieces(source, |part| storage.extend_from_slice(part));
        Ok(String::from_utf8(storage).expect("validated UTF-8 pieces"))
    }
    pub(crate) fn absorb<T>(&mut self, charged: Charged<T>) -> T {
        let Charged { storage, _memory } = charged;
        self.memory.merge(_memory);
        storage
    }
    pub(crate) fn take<T>(&mut self, result: Retained<T>) -> T {
        let owner = match Arc::try_unwrap(result.0) {
            Ok(owner) => owner,
            Err(_) => panic!("only fresh unaliased internal results may be composed"),
        };
        let Owner {
            storage,
            _allocations,
        } = owner;
        self.memory.merge(_allocations);
        storage
    }
    pub(crate) fn finish<T>(self, storage: T) -> Retained<T> {
        Retained::new(storage, self.memory)
    }
    pub(crate) fn finish_charged<T>(self, storage: T) -> Charged<T> {
        Charged::new(storage, self.memory)
    }
}

impl<T: fmt::Display> fmt::Display for Charged<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.storage.fmt(f)
    }
}

/// A vector builder with admitted replacement overlap. A replacement frees
/// the old allocation before releasing its old admission. Only private reader
/// code can mutate the builder; finished storage remains immutable.
pub(crate) struct Buffer<'a, T> {
    storage: Vec<T>,
    memory: Reservation,
    budget: &'a crate::budget::Budget,
    requested: usize,
}

impl<'a, T> Buffer<'a, T> {
    pub(crate) fn new(budget: &'a crate::budget::Budget) -> Self {
        Self {
            storage: Vec::new(),
            memory: budget.reserve(0).expect("zero-byte admission"),
            budget,
            requested: 0,
        }
    }
    fn ensure(&mut self, needed: usize) -> crate::Result<()> {
        if needed > self.requested {
            let count = self.requested.saturating_mul(2).max(4).max(needed);
            let bytes = std::alloc::Layout::array::<T>(count)
                .ok()
                .and_then(|v| u64::try_from(v.size()).ok())
                .ok_or_else(|| {
                    crate::CannotTell::new(
                        crate::Reason::BudgetSize,
                        "vector layout is not representable",
                    )
                })?;
            let memory = self.budget.reserve(bytes)?;
            let mut storage = Vec::new();
            storage.try_reserve_exact(count).map_err(|_| {
                crate::CannotTell::new(crate::Reason::BudgetMemory, "allocate reader vector")
            })?;
            storage.append(&mut self.storage);
            let old_storage = std::mem::replace(&mut self.storage, storage);
            drop(old_storage);
            self.memory = memory;
            self.requested = count;
        }
        Ok(())
    }
    pub(crate) fn push(&mut self, value: T) -> crate::Result<()> {
        let needed = self.storage.len().checked_add(1).ok_or_else(|| {
            crate::CannotTell::new(crate::Reason::BudgetSize, "vector length overflow")
        })?;
        self.ensure(needed)?;
        self.storage.push(value);
        Ok(())
    }
    pub(crate) fn extend_from_slice(&mut self, source: &[T]) -> crate::Result<()>
    where
        T: Copy,
    {
        let needed = self
            .storage
            .len()
            .checked_add(source.len())
            .ok_or_else(|| {
                crate::CannotTell::new(crate::Reason::BudgetSize, "vector length overflow")
            })?;
        self.ensure(needed)?;
        self.storage.extend_from_slice(source);
        Ok(())
    }
    pub(crate) fn truncate(&mut self, len: usize) {
        self.storage.truncate(len);
    }
    pub(crate) fn last_mut(&mut self) -> Option<&mut T> {
        self.storage.last_mut()
    }
    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.storage
    }
    pub(crate) fn pop(&mut self) -> Option<T> {
        self.storage.pop()
    }
    pub(crate) fn finish(self) -> Charged<Vec<T>> {
        Charged::new(self.storage, self.memory)
    }
}
impl<T> Deref for Buffer<'_, T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.storage
    }
}

impl<T, U: ?Sized> PartialEq<U> for Charged<T>
where
    T: PartialEq<U>,
{
    fn eq(&self, other: &U) -> bool {
        self.storage.eq(other)
    }
}

impl Charged<Vec<u8>> {
    pub(crate) fn utf8(self) -> crate::Result<Charged<String>> {
        let Self { storage, _memory } = self;
        let storage = String::from_utf8(storage).map_err(|_| {
            crate::CannotTell::new(crate::Reason::BadConfig, "invalid UTF-8 reader text")
        })?;
        Ok(Charged::new(storage, _memory))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::{Budget, Limits};
    use crate::Reason;

    #[test]
    fn shared_calls_and_aliases_hold_until_last_cross_thread_drop() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Retained<Vec<u8>>>();
        let first = Budget::new(&Limits {
            memory: 8,
            ..Limits::default()
        });
        let mut output = first.output();
        let data = output.bytes(&[42; 8]).unwrap();
        let result = output.finish(data);
        let alias = result.clone();
        let next = Budget::with_account(&first.limits, first.account());
        drop(first);
        assert_eq!(next.reserve(1).unwrap_err().reason, Reason::BudgetMemory);
        drop(result);
        assert_eq!(next.live(), 8);
        std::thread::spawn(move || {
            assert_eq!(alias[0], 42);
            drop(alias);
        })
        .join()
        .unwrap();
        assert_eq!(next.live(), 0);
        assert!(next.reserve(8).is_ok());
    }

    #[test]
    fn temporary_holds_do_not_follow_result_owners() {
        let b = Budget::new(&Limits {
            memory: 100,
            ..Limits::default()
        });
        b.hold(90).unwrap();
        let mut output = b.output();
        let storage = output.bytes(&[1; 10]).unwrap();
        let answer = output.finish(storage);
        let next = Budget::with_account(&b.limits, b.account());
        drop(b);
        assert_eq!(next.live(), 10);
        assert_eq!(answer.len(), 10);
        assert!(next.reserve(90).is_ok());
    }

    #[test]
    fn equality_uses_values_not_account_identity() {
        let a = Budget::new(&Limits::default());
        let b = Budget::new(&Limits::default());
        assert_eq!(a.output().finish(vec![1u8]), b.output().finish(vec![1u8]));
    }

    #[test]
    fn direct_storage_charge_survives_call_and_releases_after_storage_drop() {
        struct Witness {
            account: Budget,
        }
        impl Drop for Witness {
            fn drop(&mut self) {
                assert_eq!(self.account.live(), 3);
            }
        }
        let b = Budget::new(&Limits::default());
        let observer = Budget::with_account(&b.limits, b.account());
        let owner = Charged::new(Witness { account: observer }, b.reserve(3).unwrap());
        let next = Budget::with_account(&b.limits, b.account());
        drop(b);
        assert_eq!(next.live(), 3);
        drop(owner);
        assert_eq!(next.live(), 0);
    }
}
