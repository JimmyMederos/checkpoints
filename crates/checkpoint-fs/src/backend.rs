//! The containment backend seam.
//!
//! On Linux the torture suite tests the production [`DirHandle`] implementation
//! ([`std_impl`]) against the cap-std backend enabled by `cap-comparison`.
//! This module is `pub` only so integration tests
//! can parameterize over backends; it is not the public API (see
//! `docs/FS-THREAT-MODEL.md` §5 P1).
//!
//! Contract every backend must honor (FS-THREAT-MODEL §2–§3):
//!
//! - every operation resolves `name` relative to THIS opened directory
//!   handle — component-by-component, never by re-resolving an absolute
//!   path string after the root is opened (R1, C2);
//! - `open_subdir` and `open_file` never follow a symlink in the named
//!   (terminal) component (C3);
//! - a renamed or swapped ancestor after root-open cannot redirect any
//!   operation outside the tree the handle pins (R1);
//! - ENOENT surfaces as `Err` with `ErrorKind::NotFound`; the `RootedDir`
//!   layer maps that to *absent* (an answer), never to damage (C8, R3).

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// What a directory entry or lstat turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    /// FIFO, socket, device, or anything else non-regular.
    Other,
    /// The backend could not determine the type cheaply (e.g. `DT_UNKNOWN`
    /// from readdir); callers that care must lstat.
    Unknown,
}

impl EntryKind {
    pub fn describe(self) -> &'static str {
        match self {
            EntryKind::File => "regular file",
            EntryKind::Dir => "directory",
            EntryKind::Symlink => "symlink",
            EntryKind::Other => "special file",
            EntryKind::Unknown => "unknown",
        }
    }
}

impl From<std::fs::FileType> for EntryKind {
    fn from(ft: std::fs::FileType) -> Self {
        if ft.is_file() {
            EntryKind::File
        } else if ft.is_dir() {
            EntryKind::Dir
        } else if ft.is_symlink() {
            EntryKind::Symlink
        } else {
            EntryKind::Other
        }
    }
}

/// The POSIX special-file vocabulary the FILES capture names in its
/// `skipped` rows ("WHAT it was, not merely that it was skipped"): the
/// coarse [`EntryKind::Other`] could not say WHICH kind of special file a
/// tree held, and "3 entries skipped" is not something an operator can act
/// on. [`EntryKind`] itself is left untouched so existing exhaustive
/// matches in other crates keep compiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialKind {
    Fifo,
    Socket,
    BlockDevice,
    CharacterDevice,
}

impl SpecialKind {
    /// The exact spelling carried in `skipped[].kind`.
    pub fn describe(self) -> &'static str {
        match self {
            SpecialKind::Fifo => "fifo",
            SpecialKind::Socket => "socket",
            SpecialKind::BlockDevice => "block-device",
            SpecialKind::CharacterDevice => "character-device",
        }
    }
}

/// lstat-style metadata: type and length, taken without following a terminal
/// symlink (C3). `mode`/`special` carry capture facts:
/// `mode` carries the permission bits masked with
/// [`crate::rooted::MODE_MASK`] where the platform can observe them
/// (`None` on win32, where the field is omitted);
/// `special` refines [`EntryKind::Other`] into the named vocabulary above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryMeta {
    pub kind: EntryKind,
    pub len: u64,
    pub mode: Option<u32>,
    pub special: Option<SpecialKind>,
    /// The identity-and-time half of the same stat, when the backend gets it
    /// in the same call (Linux `statx`). `None` means "not observed here";
    /// a caller that wants a stat tuple then asks the platform itself.
    pub facts: Option<StatFacts>,
}

/// What one stat call says besides type, length and permission bits: the
/// inputs of a stat-cache stamp (the same fields git's index compares).
/// Every field is exactly what the kernel reported, nothing derived, so two
/// observations of an untouched file are field-for-field equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatFacts {
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: i128,
    /// Inode change time (unforgeable from userspace), nanoseconds.
    pub ctime_ns: Option<i128>,
    /// Birth time where the filesystem reports one, nanoseconds.
    pub birth_ns: Option<i128>,
    pub inode: Option<u64>,
    pub device: Option<u64>,
    /// Full `st_mode`, file-type bits included.
    pub st_mode: Option<u32>,
}

/// A directory entry yielded by enumeration: name plus best-effort type
/// (R3: enumeration is streaming and safe under concurrent mutation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: std::ffi::OsString,
    pub kind: EntryKind,
}

/// Outcome of [`DirHandle::replace_verified`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceVerified {
    /// `(dest_dir, to)` held `expected_id` and was atomically replaced by
    /// `(self, from)`; the displaced inode's link was removed without
    /// modifying its bytes.
    Replaced,
    /// `(dest_dir, to)` was absent; `(self, from)` was not moved.
    TargetAbsent,
    /// `(dest_dir, to)` did not hold `expected_id` (a different file, symlink,
    /// or directory was there). The substitute at `(dest_dir, to)` was left
    /// intact and `(self, from)` was confirmed to still hold `source_id`.
    IdentityChanged,
    /// `(dest_dir, to)` did not hold `expected_id`, AND rollback could not
    /// confirm `(self, from)` still holds `source_id` (rollback failed or a
    /// different file landed at `(self, from)`). Callers MUST NOT unlink
    /// `(self, from)` — keep it untouched and refuse.
    IdentityChangedSourceUncertain,
}

/// Outcome of [`DirHandle::sync_file_verified`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncVerified {
    /// Confirmed `(dir, name)` still denotes regular file `expected_id` and
    /// flushed it durably to storage.
    Synced,
    /// `(dir, name)` vanished, became non-regular, or changed `FileId`.
    IdentityChanged,
}

/// What the filesystem says about replacing or deleting one direct child right
/// now, asked WITHOUT changing it (Windows only; PR #3 review, F1c). The same
/// facts that would make the real delete or replace fail part way through a
/// restore, so the restore can refuse before it changes anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceProbe {
    /// A delete or replace of this entry would be accepted by the OS now.
    Free,
    /// The read-only attribute is set: Windows refuses to delete or replace it
    /// (clearing it is the person's call, never ours).
    ReadOnly,
    /// Another handle is open without `FILE_SHARE_DELETE`: a delete or replace
    /// fails with a sharing violation until it is closed.
    HeldOpen,
    /// The OS refuses for another reason (an ACL).
    Denied,
}

/// Why the open that looks at a file before it is removed (read, with delete
/// access, refusing writers) was refused by the system for sharing (Windows
/// only; PR #4 review 3, item 3). Found by asking the system with narrower
/// opens afterwards, so the refusal can say which it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharingConflict {
    /// A program has the file open with write access.
    Writer,
    /// A program has it open without allowing it to be deleted or replaced
    /// (and is not writing to it).
    NoDelete,
    /// Both of the above.
    Both,
    /// The narrower opens succeeded (the other handle is gone by now), or the
    /// backend cannot tell.
    Unknown,
}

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
    fn for_linux_directory(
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
        matches!(
            f_type,
            0xEF53 // EXT2/3/4_SUPER_MAGIC
            | 0xF2F5_2010 // F2FS_SUPER_MAGIC
            | 0x9123_683E // BTRFS_SUPER_MAGIC
            | 0x0102_1994 // TMPFS_MAGIC
            | 0x8584_58F6 // RAMFS_MAGIC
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

/// Witnessed identity of an opened handle (R2): device + inode on Unix.
/// Windows returns `Ok(None)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleIdentity {
    pub device: u64,
    pub inode: u64,
}

/// Strong private identity used to authorize publication receipts.
///
/// Windows needs the complete 128-bit `FILE_ID_INFO` value: the legacy 64-bit
/// file index is not guaranteed unique on ReFS and therefore cannot prove
/// that two live handles name one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PublicationIdentity {
    volume: u64,
    file_id: [u8; 16],
}

#[cfg(unix)]
pub(crate) fn publication_identity(file: &File) -> io::Result<PublicationIdentity> {
    use std::os::unix::fs::MetadataExt;
    let md = file.metadata()?;
    let mut file_id = [0_u8; 16];
    file_id[..8].copy_from_slice(&md.ino().to_ne_bytes());
    Ok(PublicationIdentity {
        volume: md.dev(),
        file_id,
    })
}

#[cfg(windows)]
pub(crate) fn publication_identity(file: &File) -> io::Result<PublicationIdentity> {
    windows_impl::publication_identity(file)
}

/// A file's strong identity, read from an open handle and comparable with
/// one read later from another handle: device and inode on Unix, the volume
/// and the full 128-bit `FILE_ID_INFO` on Windows. An identity can be reused
/// once its file is gone, so a caller that compares across time also
/// compares what a write changes (size, times).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId(PublicationIdentity);

/// The [`FileId`] of the file `file` is open on.
pub fn file_id(file: &File) -> io::Result<FileId> {
    publication_identity(file).map(FileId)
}

/// Open the regular file at `path` without following a link in its last
/// component (`O_NOFOLLOW | O_NONBLOCK` on Unix, so a fifo put there does not
/// block; `FILE_FLAG_OPEN_REPARSE_POINT` on Windows). `Ok(None)`: what is
/// there now is a link or not a regular file. Directories above the last
/// component are followed: a caller that must not follow them compares
/// their identities itself.
pub fn open_regular_nofollow(path: &std::path::Path, write: bool) -> io::Result<Option<File>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        options.custom_flags(flags.bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) => {
            // A link in the last place (ELOOP on Linux, EMLINK or EFTYPE
            // elsewhere), nothing there, or a directory above it replaced
            // by something else: answer, not error.
            return match std::fs::symlink_metadata(path) {
                Ok(meta) if !meta.is_file() => Ok(None),
                Err(gone)
                    if matches!(
                        gone.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    Ok(None)
                }
                _ => Err(err),
            };
        }
    };
    Ok(file.metadata()?.is_file().then_some(file))
}

/// Open the directory at `path` without following a link in its last
/// component and without blocking on whatever is there (`O_DIRECTORY |
/// O_NOFOLLOW | O_NONBLOCK`): a link or anything else that is not a
/// directory (a fifo put in its place) is `Ok(None)`. Unix only.
#[cfg(unix)]
pub fn open_directory_nofollow(path: &std::path::Path) -> io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags =
        rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)
    {
        Ok(file) => Ok(file.metadata()?.is_dir().then_some(file)),
        Err(err) => match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.is_dir() => Ok(None),
            Err(gone)
                if matches!(
                    gone.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            _ => Err(err),
        },
    }
}

/// Do two open handles denote one file? Strong identity on both platforms
/// (device and inode on Unix, the 128-bit file id on Windows).
pub fn same_file(a: &File, b: &File) -> io::Result<bool> {
    Ok(publication_identity(a)? == publication_identity(b)?)
}

/// Witness the identity of an OPEN FILE handle by fstat (R2/C4): device +
/// inode on Unix. This is how a staged file's inode is pinned across its
/// promotion rename — the post-promote verification compares the fstat
/// identity of the file AT THE PROMOTED NAME against this, proving the
/// renamed file IS the staged inode and not a swapped-in impostor.
///
/// Unix witnesses device plus inode. Windows deliberately returns `Ok(None)`
/// (a stable public behavior); publication authorization uses the
/// separate private full 128-bit `FILE_ID_INFO` witness there.
#[cfg(unix)]
pub fn file_identity(file: &File) -> io::Result<Option<HandleIdentity>> {
    use std::os::unix::fs::MetadataExt;
    let md = file.metadata()?;
    Ok(Some(HandleIdentity {
        device: md.dev(),
        inode: md.ino(),
    }))
}

/// Windows preserves the historical public "identity unavailable" answer.
#[cfg(windows)]
pub fn file_identity(_file: &File) -> io::Result<Option<HandleIdentity>> {
    Ok(None)
}

/// One opened directory handle, the unit of containment.
pub trait DirHandle: Sized {
    /// Open the root by ambient path. This is the ONLY operation in the
    /// crate that resolves an absolute path string; it is the authority
    /// acquisition step (§4).
    fn open_root(path: &Path) -> io::Result<Self>;

    /// Open a direct child directory, no-follow on the named component.
    fn open_subdir(&self, name: &OsStr) -> io::Result<Self>;

    /// [`Self::open_subdir`] asking only for the rights to list, traverse and
    /// read attributes: never the right to add an entry, so a directory whose
    /// ACL denies creation still opens. Only Windows asks for rights per
    /// handle (`open_subdir` requests `FILE_ADD_FILE` there); elsewhere the
    /// two are the same open.
    fn open_subdir_read(&self, name: &OsStr) -> io::Result<Self> {
        self.open_subdir(name)
    }

    /// A fresh handle to THIS directory (the same object, no path resolved).
    /// The default asks the backend's own `open_subdir(".")`; a backend that
    /// refuses `.` as a name (the Windows one) overrides it with a duplicated
    /// handle, so no entry point that takes a name has to accept one that
    /// means "myself".
    fn try_clone(&self) -> io::Result<Self> {
        self.open_subdir(OsStr::new("."))
    }

    /// Open the directory `components` (single path components, already
    /// validated by the caller) beneath THIS handle, no-follow on EVERY
    /// component, as one backend call. Semantically identical to cloning
    /// this handle and calling [`Self::open_subdir`] once per component —
    /// which is exactly the default — but a backend may collapse the walk
    /// into one kernel round trip (Linux `openat2` with
    /// `RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH`), with the kernel itself
    /// refusing any symlink or escape in any component. Error vocabulary
    /// is the same as `open_subdir`'s (ENOENT absent, ELOOP/ENOTDIR typed).
    /// Empty `components` yields a fresh handle to this same directory.
    fn open_path(&self, components: &[&str]) -> io::Result<Self> {
        let mut dir = self.try_clone()?;
        for component in components {
            dir = dir.open_subdir(OsStr::new(component))?;
        }
        Ok(dir)
    }

    /// Open a direct child directory like [`Self::open_subdir`], but let the
    /// KERNEL refuse to cross into a mount: on Linux `openat2` with
    /// `RESOLVE_NO_XDEV`, which fails `EXDEV` for any mount point, a bind
    /// mount of the same filesystem included (a device comparison cannot see
    /// that one: it has the parent's `st_dev`). A backend that cannot give
    /// that guarantee answers [`io::ErrorKind::Unsupported`], never a plain
    /// open: the caller decides whether to go on without the guarantee.
    fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
        let _ = name;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this backend cannot refuse to cross a mount",
        ))
    }

    /// Open this directory's parent (`..` resolved by the kernel from the
    /// held handle, never from a name), for walking a held directory's
    /// ancestry. The handle may be path-only (Linux `O_PATH`): use it for
    /// [`DirHandle::identity`] and a further `open_parent`, nothing else.
    /// `Unsupported` where the platform has no such open (Windows, whose
    /// callers compare [`Self::held_path`] instead).
    fn open_parent(&self) -> io::Result<Self>
    where
        Self: Sized,
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this backend cannot open a directory's parent by handle",
        ))
    }

    /// The directory `/` names for this process (the filesystem root, or a
    /// chroot's), opened like [`Self::open_parent`]: for its identity and
    /// [`Self::mount_tag`] only, so it needs no read permission where the
    /// platform has a search-only open.
    fn open_filesystem_root() -> io::Result<Self>
    where
        Self: Sized,
    {
        Self::open_root(Path::new("/"))
    }

    /// Which mount this handle's directory is reached through, as the kernel
    /// tells it apart (Linux `statx` mount id, Darwin `fstatfs`
    /// `f_mntonname`): two bind mounts of one directory have one identity
    /// and different tags. `None` where the platform does not say (Linux
    /// with neither `STATX_MNT_ID` nor `/proc/self/fdinfo`, Windows); the
    /// ancestry walk then refuses rather than rely on identity alone.
    fn mount_tag(&self) -> io::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// The directory's current absolute path, read from the handle itself
    /// (Windows `GetFinalPathNameByHandleW`), for platforms with no
    /// [`Self::open_parent`]. `None` where the backend does not provide it.
    fn held_path(&self) -> io::Result<Option<PathBuf>> {
        Ok(None)
    }

    /// Whether the direct child `name` (not followed) is the root of a mount,
    /// as the kernel reports it (`statx` `STATX_ATTR_MOUNT_ROOT`). `None`
    /// where the platform or the running kernel does not say (the attribute
    /// is only honoured when `stx_attributes_mask` carries it).
    fn child_is_mount_root(&self, name: &OsStr) -> io::Result<Option<bool>> {
        let _ = name;
        Ok(None)
    }

    /// Open a direct child for reading: no-follow, non-blocking (a FIFO
    /// must not hang the open), read-only.
    fn open_file(&self, name: &OsStr) -> io::Result<File>;

    /// Open a direct regular file for no-follow mutation through its handle.
    fn open_file_write(&self, name: &OsStr) -> io::Result<File> {
        let _ = name;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "write-open unavailable",
        ))
    }

    /// lstat a direct child (terminal symlink not followed).
    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta>;

    /// Read the target of a direct child symlink, VERBATIM (a link's target is data,
    /// never a path the engine resolves). The default is an honest
    /// `Unsupported` for backends that cannot read reparse targets yet;
    /// the capture lane surfaces that as a typed error rather than
    /// inventing a target.
    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        let _ = name;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this backend cannot read symlink targets",
        ))
    }

    /// Whether the direct child `name` could be deleted or replaced right now,
    /// found by trying to open it with DELETE access (the access both need) and
    /// reading its attributes; nothing is changed. `None` where the backend has
    /// nothing to say (every backend but Windows) or the entry is absent.
    fn probe_replace(&self, name: &OsStr) -> io::Result<Option<ReplaceProbe>> {
        let _ = name;
        Ok(None)
    }

    /// Enumerate this directory's entries.
    fn entries(&self) -> io::Result<Vec<DirEntryInfo>>;

    /// [`Self::entries`] as one snapshot: read in a single `getdents` call,
    /// which holds the directory's lock, so no rename, create or unlink in
    /// it lands inside the listing. A listing read in several calls is not
    /// one: on tmpfs a name renamed over while it is read can come back
    /// twice or not at all. `None` when no snapshot was taken (a backend
    /// without one, a directory past the largest buffer, the read failing,
    /// or the directory changing between the call and the end-of-directory
    /// check); [`Self::entries`] is then the answer.
    fn entries_whole(&self) -> Option<Vec<DirEntryInfo>> {
        None
    }

    /// Enumerate this directory's entries under a cardinality limit,
    /// INCREMENTALLY: the read stops the moment a `(limit + 1)`-th entry
    /// shows up, returning the distinct over-limit error
    /// ([`io::ErrorKind::QuotaExceeded`]) WITHOUT materializing the rest of
    /// the listing — the memory bound is real, not a check on an already
    /// fully-slurped vector. Backends with an
    /// incremental readdir override this; the default slurps and checks,
    /// preserving the refusal contract for backends that cannot stop early.
    fn entries_limited(&self, limit: u64) -> io::Result<Vec<DirEntryInfo>> {
        let entries = self.entries()?;
        if entries.len() as u64 > limit {
            return Err(io::Error::new(
                io::ErrorKind::QuotaExceeded,
                format!(
                    "directory holds more than {limit} entries (limit crossed during enumeration)"
                ),
            ));
        }
        Ok(entries)
    }

    /// Create a direct child directory.
    fn create_dir(&self, name: &OsStr) -> io::Result<()>;

    /// Create a direct child directory with the permission bits `mode` given
    /// to the creating call (the umask still applies). The default ignores
    /// `mode` (a backend without POSIX modes).
    fn create_dir_with_mode(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        let _ = mode;
        self.create_dir(name)
    }

    /// Create a staging file in this directory: O_CREAT|O_EXCL|O_WRONLY,
    /// no-follow — it must be impossible to stage through an existing link.
    fn create_staging(&self, name: &OsStr) -> io::Result<File>;

    /// Create a new regular file in this directory opened in append-only mode
    /// (`O_CREAT | O_EXCL | O_APPEND | O_WRONLY | O_NOFOLLOW` on Unix;
    /// `FILE_CREATE` with `FILE_APPEND_DATA` on Windows). Never follows an
    /// existing link and fails if the name already exists.
    fn create_file_append(&self, name: &OsStr) -> io::Result<File> {
        let _ = name;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "append-create unavailable",
        ))
    }

    /// Create a NEW regular file `name` like [`Self::create_staging`]
    /// (exclusive, no-follow, write-only), born with the permission bits
    /// `mode` where the create call can carry them (the umask still applies;
    /// the caller sets the mode again on the handle when the umask may have
    /// stripped a bit). The default creates the file and sets `mode` on the
    /// open handle.
    fn create_file_with_mode(&self, name: &OsStr, mode: u32) -> io::Result<File> {
        let file = self.create_staging(name)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok(file)
    }

    /// Atomically rename `from` in THIS directory to `to` in `dest_dir`.
    /// Both handles pin their directories, so the rename is
    /// destination-local by construction (C7).
    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()>;

    /// Atomically rename without replacing an existing destination.
    /// Backends without this capability must refuse, never replace.
    fn rename_noreplace(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        let _ = (from, dest_dir, to);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace rename is unavailable",
        ))
    }

    /// Atomically replace `(dest_dir, to)` with `(self, from)` ONLY IF
    /// `(dest_dir, to)` currently names the regular file `expected_id`.
    /// `source_id` is the caller's own inode at `(self, from)` so rollback
    /// verifies ownership before the caller is permitted to clean up `from`.
    ///
    /// Backends without an identity-verified swap or handle-pinned replace
    /// refuse (`Unsupported`), never falling back to a blind overwrite.
    fn replace_verified(
        &self,
        from: &OsStr,
        dest_dir: &Self,
        to: &OsStr,
        expected_id: FileId,
        source_id: FileId,
    ) -> io::Result<ReplaceVerified> {
        let _ = (from, dest_dir, to, expected_id, source_id);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "identity-verified atomic replace is unavailable",
        ))
    }

    /// Flush `(self, name)` durably to storage ONLY while it still denotes
    /// regular file `expected_id`.
    ///
    /// On Unix, `fsync` works on a read-only descriptor (falling back to a
    /// verified write handle if a filesystem rejects read-only `fsync`). On
    /// Windows (`WinDir`), `FlushFileBuffers` requires write access; if the
    /// verified file carries `FILE_ATTRIBUTE_READONLY`, `WinDir` clears it
    /// through the verified handle, flushes via a verified write handle, and
    /// restores `FILE_ATTRIBUTE_READONLY` on that handle before returning.
    fn sync_file_verified(&self, name: &OsStr, expected_id: FileId) -> io::Result<SyncVerified> {
        let file = match self.open_file(name) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(SyncVerified::IdentityChanged);
            }
            Err(e) if is_nofollow_or_dir(&e) => return Ok(SyncVerified::IdentityChanged),
            Err(e) => return Err(e),
        };
        if !file.metadata()?.is_file() || file_id(&file)? != expected_id {
            return Ok(SyncVerified::IdentityChanged);
        }
        match crate::sync_regular_file(&file) {
            Ok(()) => return Ok(SyncVerified::Synced),
            // Only a refusal to flush through a read handle retries through
            // a write handle: a writeback error (EIO, ENOSPC, ...) is
            // reported once per open file description, and a fresh one's
            // flush could succeed and hide it.
            Err(e) if crate::fsync_needs_write_handle(&e) => {}
            Err(e) => return Err(e),
        }
        drop(file);
        let writable = match self.open_file_write(name) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(SyncVerified::IdentityChanged);
            }
            Err(e) if is_nofollow_or_dir(&e) => return Ok(SyncVerified::IdentityChanged),
            Err(e) => return Err(e),
        };
        if !writable.metadata()?.is_file() || file_id(&writable)? != expected_id {
            return Ok(SyncVerified::IdentityChanged);
        }
        crate::sync_regular_file(&writable)?;
        Ok(SyncVerified::Synced)
    }

    /// Best-effort removal of a direct child file (staging cleanup, and the
    /// unlink-for-replace half of [`RootedDir::create_symlink`](crate::RootedDir::create_symlink)).
    /// Removes the NAME, never a target: a symlink is unlinked as a link
    /// A directory at `name` is an error
    /// (EISDIR-shaped), never a recursive removal.
    fn remove_file(&self, name: &OsStr) -> io::Result<()>;

    /// Open the regular file `name` so that [`Self::remove_opened_file`] can
    /// remove THAT FILE through the open handle (no-follow, never a link's
    /// target). The default is an ordinary read handle: a platform that can
    /// only unlink by name removes the name after the caller has looked at the
    /// file, and says so in its own docs. Windows overrides it with a handle
    /// that carries delete access, so the removal acts on the very file the
    /// caller looked at and not on whatever the name denotes by then.
    fn open_file_for_removal(&self, name: &OsStr) -> io::Result<File> {
        self.open_file(name)
    }

    /// Open the entry `name` ITSELF (a symbolic link, a junction or another
    /// reparse point is opened, never followed) with the access
    /// [`Self::remove_opened_file`] needs, so that a link can be removed
    /// through the handle it was looked at by and not by its name. The handle
    /// shares everything: it only pins the entry. The default is
    /// `Unsupported`, and the caller then removes by name. Windows implements
    /// it; elsewhere the entry is moved aside by name before it is looked at
    /// (`rooted/displace.rs`), which gives the same guarantee.
    fn open_entry_for_removal(&self, name: &OsStr) -> io::Result<File> {
        let _ = name;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this backend cannot open an entry itself for removal",
        ))
    }

    /// After [`Self::open_file_for_removal`] was refused for sharing: which
    /// kind of other handle is the cause. The default cannot tell.
    fn sharing_conflict(&self, name: &OsStr) -> io::Result<SharingConflict> {
        let _ = name;
        Ok(SharingConflict::Unknown)
    }

    /// Remove the file `opened` (obtained from [`Self::open_file_for_removal`]
    /// for `name`). The default unlinks the NAME; the caller has compared the
    /// name's identity with the handle's just before. Windows marks the open
    /// handle itself deleted, so a different file that took the name in
    /// between is untouched.
    fn remove_opened_file(&self, name: &OsStr, _opened: &File) -> io::Result<()> {
        self.remove_file(name)
    }

    /// Remove an EMPTY direct child directory (rmdir semantics). A
    /// non-empty directory is an error (ENOTEMPTY-shaped), never a
    /// recursive removal — the kernel refusal IS the husk-pass guard.
    fn remove_dir(&self, name: &OsStr) -> io::Result<()>;

    /// Create a symlink at direct child `name` pointing at `target`
    /// VERBATIM. The target is data, never a path the engine resolves: it is
    /// not validated, not required to exist, and may point anywhere — inside
    /// or outside the root (A5: links may point anywhere; only traversal is
    /// contained). Must NOT follow or overwrite an existing entry at `name`
    /// (EEXIST-shaped failure; replacement is `RootedDir`'s
    /// unlink-then-create discipline).
    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()>;

    /// Set the permission bits of direct child `name` WITHOUT following a
    /// terminal symlink: the mode is applied through a no-follow opened
    /// handle (fchmod discipline), so an entry swapped to a symlink between
    /// the caller's lstat and this call fails no-follow-shaped instead of
    /// chmodding the link's target (A3). Callers mask `mode` with
    /// [`crate::rooted::MODE_MASK`] before it reaches here.
    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()>;

    /// fsync this directory handle (R5). Returns `Ok(false)` where the
    /// platform cannot sync a directory (a no-op on win32);
    /// on Linux this is `Ok(true)` after a real fsync.
    fn sync_dir(&self) -> io::Result<bool>;

    /// Flush everything written to the filesystem that holds this directory
    /// (`syncfs` on Linux), data and metadata, and report a writeback error
    /// any earlier write on it met. One barrier for a restore that wrote
    /// thousands of files with `fsync: false`. Returns `Ok(false)` where the
    /// platform has no such call; the caller must then have synced each file
    /// itself (see [`crate::FILESYSTEM_SYNC_AVAILABLE`]).
    fn sync_filesystem(&self) -> io::Result<bool> {
        Ok(false)
    }

    /// How the filesystem holding this directory compares and accepts names
    /// (docs/HAZARDS.md W23, W24). The default is the platform's: NTFS on
    /// Windows, case-sensitive POSIX names elsewhere. The Linux backend asks
    /// the filesystem itself, since Linux mounts FAT, exFAT, SMB and NTFS too.
    fn name_semantics(&self) -> NameSemantics {
        NameSemantics::PLATFORM
    }

    /// The APFS name policy identified from this held directory, if available.
    fn apfs_name_policy(&self) -> Option<crate::apfs::ApfsNamePolicy> {
        None
    }

    /// Witness the identity of this handle (R2).
    fn identity(&self) -> io::Result<HandleIdentity>;

    /// The STRONG identity of this directory, comparable with [`file_id`] of
    /// another handle: device and inode where [`Self::identity`] already is
    /// that, the volume and full 128-bit `FILE_ID_INFO` on Windows (whose
    /// [`Self::identity`] is the legacy 64-bit index, not unique on ReFS).
    fn file_id(&self) -> io::Result<FileId> {
        let identity = self.identity()?;
        let mut file_id = [0_u8; 16];
        file_id[..8].copy_from_slice(&identity.inode.to_ne_bytes());
        Ok(FileId(PublicationIdentity {
            volume: identity.device,
            file_id,
        }))
    }
}

/// A DISTINGUISHED marker error type: ONLY the fallback backend's refusals
/// carry it, so the error layer maps exactly those to the typed
/// `fs/platform-unavailable` verdict — generic Unsupported errors from any
/// other source keep their own spelling (a blanket kind-mapping would
/// misdiagnose unrelated unsupported operations as whole-platform gaps).
#[derive(Debug)]
pub struct PlatformGap(pub &'static str);

impl std::fmt::Display for PlatformGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: ckpt cannot do this safely on this platform yet (there is no filesystem backend that guarantees it stays inside the directory)",
            self.0
        )
    }
}

impl std::error::Error for PlatformGap {}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_nofollow_or_dir(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::IsADirectory
        || e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn is_nofollow_or_dir(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::IsADirectory
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod exchange;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use exchange::unix_replace_verified;

/// The descriptor backend: `*at` syscalls relative to held descriptors
/// through rustix. Linux and macOS select it as [`crate::PlatformDir`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "std_impl.rs"]
pub mod std_impl;

/// The cap-std backend (under evaluation — `docs/DEPENDENCY_POLICY.md`).
/// Linux-only: it exists as the comparison backend against the std
/// `/proc/self/fd` implementation, and its raw-flag escapes below assume the
/// Linux ABI. The Windows containment backend is `windows_impl`.
#[cfg(all(target_os = "linux", feature = "cap-comparison"))]
#[path = "cap_impl.rs"]
pub mod cap_impl;

/// The Windows backend: handle-relative opens via `NtCreateFile` with
/// `OBJ_DONT_REPARSE` (no-follow per component, C3) over `windows-sys`.
/// This is the ONE module where the threat model's unsafe honesty rule (§6
/// U2) permits unsafe: direct OS integration on Windows genuinely requires
/// it (U3), so it is isolated here with stated invariants, an
/// `#[allow(unsafe_code)]` scoped to this module only (the crate root is
/// `#![deny(unsafe_code)]`), and the hostile suite runs against it. Every
/// other module in the crate — and every other crate in the workspace —
/// remains unsafe-free.
#[cfg(windows)]
#[path = "windows_impl.rs"]
pub mod windows_impl;

/// The platform-availability fallback: selected on unix other than Linux
/// and macOS (compiled on macOS too, so CI builds it) and refuses every
/// operation at runtime — a certified backend needs evidence, never an
/// assumption.
#[cfg(not(any(target_os = "linux", windows)))]
#[path = "unavailable_impl.rs"]
pub mod unavailable_impl;
