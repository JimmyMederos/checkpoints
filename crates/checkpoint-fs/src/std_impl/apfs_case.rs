//! The case rule of an APFS volume, read from the volume itself.
//!
//! Looking names up cannot prove that a volume distinguishes case: any
//! sequence of lookups can be matched by ordinary concurrent activity (an
//! atomic save, an entry renamed away and back, an update rolled back). The
//! volume's personality is a property of the mount, reported race-free by
//! `fstatfs` on the held directory: case-sensitive APFS has its own
//! `f_fssubtype`. Only a subtype known to be case-sensitive (pinned by the
//! staged tests on a case-sensitive image) turns folding off; every other
//! APFS subtype folds, which refuses rather than risks a case collision.

use super::StdDir;
use crate::apfs::ApfsNamePolicy;

/// `f_fssubtype` values of case-sensitive APFS. The staged case-sensitive
/// image reports 0 on both Apple silicon and Intel runners; the staged
/// case-insensitive image reports something else, and
/// `name_semantics::apfs_native_lookups_agree_with_the_component_policy`
/// fails on either image if that changes. Undocumented by Apple, hence an
/// allowlist: any other subtype (encrypted personalities included) folds.
const CASE_SENSITIVE_APFS_SUBTYPES: &[u32] = &[0];

impl StdDir {
    /// The APFS comparison policy for this held directory, or `None` when
    /// the directory is not on APFS.
    pub(crate) fn apfs_name_policy(&self) -> Option<ApfsNamePolicy> {
        let stat = rustix::fs::fstatfs(&self.file).ok()?;
        if !stat
            .f_fstypename
            .starts_with(&[b'a' as _, b'p' as _, b'f' as _, b's' as _, 0])
        {
            return None;
        }
        Some(ApfsNamePolicy::new(
            CASE_SENSITIVE_APFS_SUBTYPES.contains(&stat.f_fssubtype),
        ))
    }
}
