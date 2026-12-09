//! Linux directory name semantics and per-directory casefold capability.

use rustix::io::retry_on_intr;

use super::StdDir;
use crate::backend::NameSemantics;

pub(super) fn linux_name_semantics(dir: &StdDir) -> NameSemantics {
    // A filesystem that cannot be asked is not assumed to be POSIX.
    let Ok(stat) = retry_on_intr(|| rustix::fs::fstatfs(&dir.file)) else {
        return NameSemantics::STRICTEST;
    };
    let by_type = NameSemantics::of_linux_magic(stat.f_type as u32);
    if by_type.folds_boundaries() {
        return by_type;
    }
    // A known POSIX type can still fold HERE: an ext4 / f2fs / tmpfs `+F`
    // directory (Unicode full folding, which the NTFS fold approximates;
    // HAZARDS W24), xfs ascii-ci, zfs casesensitivity, an overlay over
    // any of them. Ask this directory: its casefold flag first.
    const FS_CASEFOLD_FL: u32 = 0x4000_0000;
    if retry_on_intr(|| rustix::fs::ioctl_getflags(&dir.file))
        .is_ok_and(|flags| flags.bits() & FS_CASEFOLD_FL != 0)
    {
        return NameSemantics {
            case_insensitive: true,
            ..NameSemantics::default()
        };
    }
    // A type that folds only through that flag (ext4, f2fs, tmpfs,
    // btrfs, ramfs, bcachefs) is exact here. One that can fold
    // filesystem-wide without a flag (xfs ascii-ci, zfs, an overlay or
    // ecryptfs over either) is
    // probed, and folds the boundaries when the probe cannot answer.
    if !NameSemantics::linux_type_may_fold(stat.f_type as u32) {
        return NameSemantics::default();
    }
    match dir.case_probe() {
        Some(false) => NameSemantics::default(),
        Some(true) => NameSemantics {
            case_insensitive: true,
            ..NameSemantics::default()
        },
        None => NameSemantics {
            may_fold_case: true,
            ..NameSemantics::default()
        },
    }
}

pub(super) fn linux_supports_per_dir_casefold(dir: &StdDir) -> bool {
    let Ok(stat) = retry_on_intr(|| rustix::fs::fstatfs(&dir.file)) else {
        return false;
    };
    NameSemantics::linux_type_supports_per_dir_casefold(stat.f_type as u32)
}
