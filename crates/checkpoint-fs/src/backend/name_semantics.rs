//! [`NameSemantics`]: how a destination filesystem compares and accepts
//! names.

/// How a destination filesystem compares and accepts names. Every answer
/// errs toward folding when the filesystem cannot be told apart: a fold that
/// was not needed leaves a `.GIT` directory unrestored (reported) or refuses
/// a restore the person can route around (`take` of the other paths); a
/// missing fold writes into `.git` or the store through `.GIT` or `GIT~1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NameSemantics {
    /// KNOWN: two names that differ only in case open one file (NTFS, FAT,
    /// exFAT, SMB, a casefold directory, a case probe that saw it). Folds the
    /// boundaries and refuses manifests whose names collide by case.
    pub case_insensitive: bool,
    /// KNOWN: Win32 name rules apply (8.3 short names resolve to long names,
    /// a trailing dot or space is stripped, device names are devices).
    pub ntfs_names: bool,
    /// CANNOT TELL: a filesystem this code does not know to be POSIX (9p,
    /// NFS, hfsplus, an unlisted type). It may fold case and may resolve
    /// aliases, so the boundaries fold and alias-shaped names (8.3 shapes, a
    /// trailing dot or space) are refused; nothing else is (no collision or
    /// Win32-character refusals on what is most often a POSIX export).
    pub uncertain: bool,
    /// CANNOT TELL, on a known POSIX type where reading the casefold flag
    /// failed unexpectedly or where a type that can fold without the flag
    /// (xfs ascii-ci, zfs casesensitivity, an overlay over either) gave the
    /// case probe no evidence. Boundaries fold without 8.3 alias refusals.
    pub may_fold_case: bool,
}

impl NameSemantics {
    /// This platform's own filesystem: NTFS on Windows, POSIX elsewhere.
    pub const PLATFORM: NameSemantics = NameSemantics {
        case_insensitive: cfg!(windows),
        ntfs_names: cfg!(windows),
        uncertain: false,
        may_fold_case: false,
    };

    /// The strictest answer: NTFS rules, for a filesystem that cannot be
    /// asked at all.
    pub const STRICTEST: NameSemantics = NameSemantics {
        case_insensitive: true,
        ntfs_names: true,
        uncertain: true,
        may_fold_case: true,
    };

    /// Combine the flag and probe for a known POSIX directory. A failed
    /// flag query leaves case folding possible, even if the probe does
    /// not see it. A positive probe still establishes case insensitivity.
    #[cfg(target_os = "linux")]
    pub(crate) fn for_linux_directory(
        flags: rustix::io::Result<rustix::fs::IFlags>,
        may_fold_without_flag: bool,
        probe: impl FnOnce() -> Option<bool>,
    ) -> Self {
        use rustix::io::Errno;
        const FS_CASEFOLD_FL: u32 = 0x4000_0000;
        let insensitive = Self {
            case_insensitive: true,
            ..Self::default()
        };
        let flags_unknown = match flags {
            Ok(flags) if flags.bits() & FS_CASEFOLD_FL != 0 => return insensitive,
            Ok(_) | Err(Errno::NOTTY | Errno::OPNOTSUPP) => false,
            Err(_) => true,
        };
        if !flags_unknown && !may_fold_without_flag {
            return Self::default();
        }
        match probe() {
            Some(true) => insensitive,
            Some(false) if !flags_unknown => Self::default(),
            _ => Self {
                may_fold_case: true,
                ..Self::default()
            },
        }
    }

    /// Compare the restore boundaries (`.git`, the store, the floors) under
    /// the NTFS fold: wherever one name can, or might, open another.
    pub fn folds_boundaries(self) -> bool {
        self.case_insensitive || self.ntfs_names || self.uncertain || self.may_fold_case
    }

    /// True only when the directory is PROVEN to fold case — never when it is
    /// merely `uncertain` (9p, NFS, `STRICTEST` fallback) or `may_fold_case`
    /// (empty/numeric overlayfs, XFS, ZFS). Deletes and outcome verification
    /// may fold only where this is true.
    pub fn is_proven_case_insensitive(self) -> bool {
        self.case_insensitive && !self.uncertain
    }

    /// Refuse names that may be aliases of other names (8.3 shapes, a
    /// trailing dot or space): where Win32 rules apply or might.
    pub fn refuses_aliases(self) -> bool {
        self.ntfs_names || self.uncertain
    }

    /// Both answers, field by field.
    pub fn or(self, other: NameSemantics) -> NameSemantics {
        NameSemantics {
            case_insensitive: self.case_insensitive || other.case_insensitive,
            ntfs_names: self.ntfs_names || other.ntfs_names,
            uncertain: self.uncertain || other.uncertain,
            may_fold_case: self.may_fold_case || other.may_fold_case,
        }
    }

    /// What a Linux filesystem magic (`statfs.f_type`) alone implies.
    ///
    /// - Windows-like (vfat, exFAT, SMB, CIFS, NTFS, and FUSE, which carries
    ///   ntfs-3g and exfat-fuse and cannot be told apart from `f_type`):
    ///   case-insensitive with Win32 names.
    /// - Known POSIX (the default): ext2/3/4, f2fs, btrfs, tmpfs, ramfs,
    ///   bcachefs ([`Self::linux_type_folds_only_by_flag`]) and
    ///   xfs, zfs, overlayfs, ecryptfs ([`Self::linux_type_may_fold`]). Several CAN
    ///   fold (casefold directories; xfs ascii-ci, zfs casesensitivity, an
    ///   overlay over either): the caller asks the directory itself
    ///   (`FS_CASEFOLD_FL`, and for the second group a case probe that folds
    ///   the boundaries when it cannot answer) before it trusts this.
    /// - Anything else (9p, as WSL's drvfs over NTFS; NFS, possibly from a
    ///   macOS, Windows or case-insensitive server; hfsplus; ceph; ...):
    ///   `uncertain`.
    pub fn of_linux_magic(f_type: u32) -> NameSemantics {
        const WINDOWS_LIKE: NameSemantics = NameSemantics {
            case_insensitive: true,
            ntfs_names: true,
            uncertain: false,
            may_fold_case: false,
        };
        match f_type {
            0x4d44 // MSDOS_SUPER_MAGIC (vfat, msdos: short names, trailing dots)
            | 0x2011_BAB0 // EXFAT_SUPER_MAGIC
            | 0xFE53_4D42 // SMB2_MAGIC_NUMBER
            | 0xFF53_4D42 // CIFS_SUPER_MAGIC
            | 0x517B // SMB_SUPER_MAGIC
            | 0x7366_746e // NTFS3_SUPER_MAGIC
            | 0x5346_544e // NTFS_SB_MAGIC
            | 0x6573_5546 // FUSE_SUPER_MAGIC (fuse and fuseblk)
            => WINDOWS_LIKE,
            t if Self::linux_type_folds_only_by_flag(t) || Self::linux_type_may_fold(t) => {
                NameSemantics::default()
            }
            _ => NameSemantics {
                uncertain: true,
                may_fold_case: false,
                ..NameSemantics::default()
            },
        }
    }

    /// Known POSIX types that fold case ONLY through a per-directory flag
    /// (`FS_CASEFOLD_FL`: ext4, f2fs, tmpfs, bcachefs), or never (btrfs,
    /// ramfs): with the flag
    /// clear, a directory there is exact.
    pub fn linux_type_folds_only_by_flag(f_type: u32) -> bool {
        Self::linux_type_supports_per_dir_casefold(f_type)
            || matches!(
                f_type,
                0x9123_683E // BTRFS_SUPER_MAGIC
                | 0x8584_58F6 // RAMFS_MAGIC
            )
    }

    /// Known POSIX types on Linux where individual directories carry an
    /// independent `FS_CASEFOLD_FL` (`+F` / `-F`) flag (so a `+F` subdir can
    /// sit under a CS root and a `-F` subdir can sit under a `+F` parent).
    pub fn linux_type_supports_per_dir_casefold(f_type: u32) -> bool {
        matches!(
            f_type,
            0xEF53 // EXT2/3/4_SUPER_MAGIC
            | 0xF2F5_2010 // F2FS_SUPER_MAGIC
            | 0x0102_1994 // TMPFS_MAGIC
            | 0xCA45_1A4E // BCACHEFS_SUPER_MAGIC
        )
    }

    /// Known POSIX types that CAN fold case filesystem-wide without a flag
    /// to read (xfs ascii-ci, zfs casesensitivity=insensitive|mixed, an
    /// overlay or an ecryptfs with plaintext names over either): only a case
    /// probe of the directory tells.
    pub fn linux_type_may_fold(f_type: u32) -> bool {
        matches!(
            f_type,
            0x5846_5342 // XFS_SUPER_MAGIC
            | 0x2FC1_2FC1 // ZFS_SUPER_MAGIC
            | 0x794C_7630 // OVERLAYFS_SUPER_MAGIC
            | 0xF15F // ECRYPTFS_SUPER_MAGIC
        )
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn linux_name_probe_preserves_positive_evidence_after_a_flags_error() {
    use rustix::io::Errno;
    for may_fold_without_flag in [false, true] {
        let insensitive =
            NameSemantics::for_linux_directory(Err(Errno::IO), may_fold_without_flag, || {
                Some(true)
            });
        assert!(insensitive.case_insensitive);
        assert!(!insensitive.may_fold_case);
        for probe in [Some(false), None] {
            let unknown =
                NameSemantics::for_linux_directory(Err(Errno::IO), may_fold_without_flag, || probe);
            assert!(!unknown.case_insensitive);
            assert!(unknown.may_fold_case);
            assert!(!unknown.refuses_aliases());
        }
    }
    // Every other error (a seccomp ENOSYS, EPERM, EACCES, EIO, EINVAL) is
    // "cannot tell": it folds the boundaries, and on a per-directory
    // casefold filesystem the restore refuses (casefold_guard, #136).
    for unknown in [
        Errno::PERM,
        Errno::ACCESS,
        Errno::NOSYS,
        Errno::IO,
        Errno::INVAL,
    ] {
        let semantics = NameSemantics::for_linux_directory(Err(unknown), false, || None);
        assert!(semantics.folds_boundaries(), "{unknown:?}");
        assert!(semantics.may_fold_case, "{unknown:?}");
    }
    for unsupported in [Errno::NOTTY, Errno::OPNOTSUPP] {
        assert_eq!(
            NameSemantics::for_linux_directory(Err(unsupported), false, || panic!("no probe")),
            NameSemantics::default()
        );
        assert!(
            NameSemantics::for_linux_directory(Err(unsupported), true, || Some(true))
                .case_insensitive
        );
    }
}
