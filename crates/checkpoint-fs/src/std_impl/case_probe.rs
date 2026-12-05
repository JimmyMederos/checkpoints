//! Corroborate a case-sensitive answer across a read-only spelling probe.

use std::ffi::OsStr;
use std::io;

use super::StdDir;
use crate::backend::{DirHandle, HandleIdentity};

impl StdDir {
    pub(super) fn case_entry_identity(&self, name: &OsStr) -> io::Result<HandleIdentity> {
        let facts = self.symlink_metadata(name)?.facts;
        facts
            .and_then(|facts| {
                Some(HandleIdentity {
                    device: facts.device?,
                    inode: facts.inode?,
                })
            })
            .ok_or_else(|| io::Error::other("case probe could not read the entry identity"))
    }
}

/// A case-sensitive answer needs the same original entry on both sides of
/// the alternate lookup. An atomic replacement can otherwise look like two
/// distinct case-sensitive names, or an absent alternate spelling. An alias
/// to the original can conservatively report folding without a second read.
pub(super) fn probe_case(
    mut original: impl FnMut() -> io::Result<HandleIdentity>,
    flipped: impl FnOnce() -> io::Result<HandleIdentity>,
) -> Option<bool> {
    let before = original().ok()?;
    match flipped() {
        Ok(alternate) if alternate == before => return Some(true),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    (original().ok()? == before).then_some(false)
}

/// The APFS variant: only positive evidence proves case sensitivity. Two
/// listed names that differ only in case must be distinct entries, and the
/// first must name the same entry before and after the second is observed.
/// An absent spelling is not evidence (another process may have renamed the
/// entry away and back), so it is inconclusive and the caller assumes the
/// volume folds. A lookup of the other spelling that opens the same entry
/// shows folding.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn probe_case_positive(
    mut original: impl FnMut() -> io::Result<HandleIdentity>,
    other: impl FnOnce() -> io::Result<HandleIdentity>,
) -> Option<bool> {
    let before = original().ok()?;
    match other() {
        Ok(alternate) if alternate == before => Some(true),
        Ok(_) => (original().ok()? == before).then_some(false),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: HandleIdentity = HandleIdentity {
        device: 1,
        inode: 2,
    };
    const B: HandleIdentity = HandleIdentity {
        device: 1,
        inode: 3,
    };
    const OTHER_DEVICE: HandleIdentity = HandleIdentity {
        device: 2,
        inode: 2,
    };

    fn observe(
        before: HandleIdentity,
        flipped: Option<HandleIdentity>,
        after: Option<HandleIdentity>,
    ) -> Option<bool> {
        let observation = |entry: Option<HandleIdentity>| {
            entry.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        };
        let mut originals = [Some(before), after].into_iter();
        probe_case(
            || observation(originals.next().unwrap()),
            || observation(flipped),
        )
    }

    #[test]
    fn a_replaced_original_cannot_prove_sensitivity() {
        assert_eq!(observe(A, Some(B), Some(B)), None);
        assert_eq!(observe(A, Some(B), Some(OTHER_DEVICE)), None);
    }

    #[test]
    fn an_absent_flipped_entry_with_an_unstable_original_is_inconclusive() {
        assert_eq!(observe(A, None, Some(B)), None);
        assert_eq!(observe(A, None, None), None);
    }

    #[test]
    fn a_stable_original_with_an_absent_flipped_entry_proves_sensitivity() {
        assert_eq!(observe(A, None, Some(A)), Some(false));
    }

    #[test]
    fn a_stable_original_with_a_distinct_flipped_entry_proves_sensitivity() {
        assert_eq!(observe(A, Some(B), Some(A)), Some(false));
    }

    fn observe_positive(
        before: HandleIdentity,
        other: Option<HandleIdentity>,
        after: Option<HandleIdentity>,
    ) -> Option<bool> {
        let observation = |entry: Option<HandleIdentity>| {
            entry.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        };
        let mut originals = [Some(before), after].into_iter();
        probe_case_positive(
            || observation(originals.next().unwrap()),
            || observation(other),
        )
    }

    #[test]
    fn apfs_an_absent_spelling_never_proves_sensitivity() {
        // Renamed away and back between the reads: the same entry before
        // and after, the other spelling absent in between.
        assert_eq!(observe_positive(A, None, Some(A)), None);
        assert_eq!(observe_positive(A, None, None), None);
    }

    #[test]
    fn apfs_two_distinct_stable_spellings_prove_sensitivity() {
        assert_eq!(observe_positive(A, Some(B), Some(A)), Some(false));
        assert_eq!(observe_positive(A, Some(B), Some(B)), None);
        assert_eq!(observe_positive(A, Some(B), None), None);
        assert_eq!(observe_positive(A, Some(A), None), Some(true));
    }

    #[test]
    fn an_equal_flipped_entry_proves_folding_without_a_second_read() {
        let mut calls = 0;
        let folds = probe_case(
            || {
                calls += 1;
                assert_eq!(calls, 1);
                Ok(A)
            },
            || Ok(A),
        );
        assert_eq!(folds, Some(true));
        assert_eq!(
            probe_case(
                || Ok(A),
                || Err(io::Error::from(io::ErrorKind::PermissionDenied))
            ),
            None,
        );
    }
}
