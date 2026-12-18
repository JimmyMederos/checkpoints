//! The kernel's mount table, read as data.
//!
//! A bind mount of a directory from the SAME filesystem has the same
//! `st_dev` as the directory it is mounted under, so no device comparison can
//! find it; the only complete answer to "is there a mount under this tree" is
//! the mount table itself (`/proc/self/mountinfo` on Linux). This module
//! reads it, decodes it and says which mount points lie at or beneath a
//! directory. It decides nothing about what to do with them: capture skips
//! them, reclaim refuses.
//!
//! The table is read fail-closed: a line that does not parse is an error for
//! the whole table, never a line quietly dropped, because the dropped line
//! could be the one that matters.
//!
//! The generic table helpers use Linux mountinfo. On other platforms the
//! answer is "none found" (Windows volume mount points and junctions are
//! reparse points, which the Windows backend's no-reparse open refuses to
//! enter and classifies as links). On macOS every rooted authority refuses
//! to cross a mount (`crate::UNPRIVILEGED_MOUNTS`): each directory it opens
//! is compared with its parent by device and by the path its filesystem is
//! mounted at (`fstatfs` `f_mntonname`, `DirHandle::open_subdir_no_xdev`), so
//! a nullfs or FUSE volume that shares a device number is caught too. Darwin
//! status snapshots mounts separately to distinguish known and late mounts.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::DarwinMounts;

/// Why the mount table could not be read or understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountTableError(pub String);

impl std::fmt::Display for MountTableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MountTableError {}

/// Decode the octal escapes `mountinfo` uses inside a path field: the kernel
/// writes a space, tab, newline and backslash as `\040`, `\011`, `\012` and
/// `\134` (any byte may be written this way). A backslash that does not
/// start three octal digits is kept as a literal backslash.
pub fn unescape_mount_field(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        if field[i] == b'\\' && is_octal_triplet(&field[i + 1..]) {
            let value = u32::from(field[i + 1] - b'0') * 64
                + u32::from(field[i + 2] - b'0') * 8
                + u32::from(field[i + 3] - b'0');
            out.push((value & 0xff) as u8);
            i += 4;
        } else {
            out.push(field[i]);
            i += 1;
        }
    }
    out
}

/// Do the first three bytes of `bytes` exist and all be octal digits?
fn is_octal_triplet(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[..3].iter().all(|b| (b'0'..=b'7').contains(b))
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Every mount point named by a `mountinfo` table (field 5 of each line:
/// `id parent major:minor root MOUNT-POINT options [optional...] - fstype
/// source superopts`), decoded. A line without the fields, or without the
/// ` - ` separator that closes the optional fields, makes the whole table an
/// error.
pub fn parse_mountinfo(table: &[u8]) -> Result<Vec<PathBuf>, MountTableError> {
    let mut points = Vec::new();
    for (number, line) in table.split(|b| *b == b'\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
        let separator = fields.iter().position(|f| *f == b"-");
        if fields.len() < 7 || separator.is_none_or(|at| at < 6) {
            return Err(MountTableError(format!(
                "line {} of the mount table is not in the documented mountinfo format",
                number + 1
            )));
        }
        let point = unescape_mount_field(fields[4]);
        if point.first() != Some(&b'/') {
            return Err(MountTableError(format!(
                "line {} of the mount table names a mount point that is not an absolute path",
                number + 1
            )));
        }
        points.push(path_from_bytes(point));
    }
    Ok(points)
}

/// Where the directory `path` (canonical), reached through the mount `id`, is
/// in the file system itself: the device, and the path from the top of that file
/// system. Two bind mounts of one directory lead to one such place; one device
/// and inode number may be two directories (overlayfs without `xino`). `None`:
/// the table does not say.
pub fn place_in(table: &[u8], id: u64, path: &Path) -> Option<(Vec<u8>, PathBuf)> {
    let id = id.to_string();
    let mut lines = table.split(|b| *b == b'\n');
    let line = lines.find(|line| line.split(|b| *b == b' ').next() == Some(id.as_bytes()))?;
    let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
    let (device, root, point) = (fields.get(2)?, fields.get(3)?, fields.get(4)?);
    let below = path.strip_prefix(path_from_bytes(unescape_mount_field(point)));
    let root = path_from_bytes(unescape_mount_field(root));
    Some((device.to_vec(), root.join(below.ok()?)))
}

/// The mount points strictly beneath `root` (the root's own mount point, when
/// it has one, is not nested), from a parsed table. `root` must already be
/// canonical. Returned as `/`-separated paths relative to `root`, sorted.
pub fn nested_in(table: &[PathBuf], root: &Path) -> Vec<String> {
    let mut found: Vec<String> = table
        .iter()
        .filter(|point| point.as_path() != root)
        .filter_map(|point| point.strip_prefix(root).ok())
        .map(|rest| {
            rest.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .filter(|rel| !rel.is_empty())
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The mount points beneath `root`, as `/`-separated paths relative to it,
/// sorted. `root` is canonicalized first (symlinks resolved), because the
/// table spells every mount point canonically. The root's own mount point,
/// when it has one, is not "nested" and is not listed.
#[cfg(target_os = "linux")]
pub fn nested_mounts(root: &Path) -> Result<Vec<String>, MountTableError> {
    let canonical = std::fs::canonicalize(root).map_err(|e| {
        MountTableError(format!(
            "cannot resolve {} to read the mount table against it: {e}",
            root.display()
        ))
    })?;
    let table = std::fs::read("/proc/self/mountinfo")
        .map_err(|e| MountTableError(format!("cannot read /proc/self/mountinfo: {e}")))?;
    let points = parse_mountinfo(&table)?;
    Ok(nested_in(&points, &canonical))
}

/// Can this system make the kernel refuse to cross a mount (`openat2` with
/// `RESOLVE_NO_XDEV`, Linux 5.6)? A delete that must not cross one needs it;
/// asking up front lets a reclaim refuse BEFORE it saves and moves anything,
/// instead of failing at the first directory. Windows has the equivalent in
/// its no-reparse open; other platforms have no certified backend.
#[cfg(target_os = "linux")]
pub fn can_refuse_to_cross_mounts() -> bool {
    use rustix::fs::{openat2, Mode, OFlags, ResolveFlags, CWD};
    use rustix::io::{retry_on_intr, Errno};
    !matches!(
        retry_on_intr(|| openat2(
            CWD,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_XDEV,
        )),
        Err(Errno::NOSYS | Errno::PERM)
    )
}

/// See the Linux definition.
#[cfg(windows)]
pub fn can_refuse_to_cross_mounts() -> bool {
    true
}

/// Not claimed here: on macOS nothing that deletes a tree runs yet (the CLI
/// refuses those verbs), and other platforms have no certified backend.
#[cfg(not(any(target_os = "linux", windows)))]
pub fn can_refuse_to_cross_mounts() -> bool {
    false
}

/// Is `path` itself a mount point (its canonical path is in the table)?
#[cfg(target_os = "linux")]
pub fn is_mount_point(path: &Path) -> Result<bool, MountTableError> {
    let canonical = std::fs::canonicalize(path).map_err(|e| {
        MountTableError(format!(
            "cannot resolve {} to read the mount table against it: {e}",
            path.display()
        ))
    })?;
    let table = std::fs::read("/proc/self/mountinfo")
        .map_err(|e| MountTableError(format!("cannot read /proc/self/mountinfo: {e}")))?;
    Ok(parse_mountinfo(&table)?.contains(&canonical))
}

/// There is no mount table to read here: see the module docs.
#[cfg(not(target_os = "linux"))]
pub fn is_mount_point(_path: &Path) -> Result<bool, MountTableError> {
    Ok(false)
}

/// There is no mount table to read here: see the module docs.
#[cfg(not(target_os = "linux"))]
pub fn nested_mounts(_root: &Path) -> Result<Vec<String>, MountTableError> {
    Ok(Vec::new())
}

/// Whether `path` (a terminal symlink is not followed) is the root of a mount,
/// per the kernel's own `statx` attribute (`STATX_ATTR_MOUNT_ROOT`, Linux
/// 5.8). `Ok(None)` when the kernel does not report the attribute (it says so
/// in `stx_attributes_mask`; an older kernel leaves it out, and that is "can't
/// tell", never "no"). This is for a read-only scan that takes no action; a
/// walk that acts uses [`crate::RootedDir::child_is_mount_root`] relative to a
/// held handle instead.
#[cfg(target_os = "linux")]
pub fn path_is_mount_root(path: &Path) -> std::io::Result<Option<bool>> {
    use rustix::fs::{statx, AtFlags, StatxAttributes, StatxFlags, CWD};
    use rustix::io::{retry_on_intr, Errno};
    match retry_on_intr(|| statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::TYPE)) {
        Ok(stx) => Ok(stx
            .stx_attributes_mask
            .contains(StatxAttributes::MOUNT_ROOT)
            .then(|| stx.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))),
        Err(Errno::NOSYS | Errno::PERM) => Ok(None),
        Err(e) => Err(std::io::Error::from(e)),
    }
}

/// No such attribute here: see the module docs.
#[cfg(not(target_os = "linux"))]
pub fn path_is_mount_root(_path: &Path) -> std::io::Result<Option<bool>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const TABLE: &[u8] = b"\
22 28 0:21 / /sys rw,nosuid shared:7 - sysfs sysfs rw\n\
36 35 98:0 /mnt1 /work/ws/with\\040space\\011tab rw,noatime master:1 - ext3 /dev/root rw\n\
37 35 98:0 /x /work/ws/back\\134slash rw - ext4 /dev/sda1 rw\n\
38 35 8:1 / /work/ws rw - ext4 /dev/sda1 rw\n\
39 35 8:1 /o /work/ws/deep/er/mnt rw shared:1 master:2 - ext4 /dev/sda1 rw\n\
40 35 8:1 /o /work/ws-other/mnt rw - ext4 /dev/sda1 rw\n";

    #[test]
    fn octal_escapes_decode_to_the_bytes_they_stand_for() {
        assert_eq!(unescape_mount_field(b"a\\040b"), b"a b");
        assert_eq!(unescape_mount_field(b"t\\011\\012n\\134z"), b"t\t\nn\\z");
        // Not an escape: kept literally.
        assert_eq!(unescape_mount_field(b"a\\04"), b"a\\04");
        assert_eq!(unescape_mount_field(b"a\\9zz"), b"a\\9zz");
        assert_eq!(unescape_mount_field(b"trail\\"), b"trail\\");
        // A high byte round-trips.
        assert_eq!(unescape_mount_field(b"\\377"), vec![0xff]);
    }

    // /proc/self/mountinfo is Linux's, and its paths are POSIX paths (the
    // nesting comparison is component-wise on `/`); Windows has no such table.
    #[cfg(unix)]
    #[test]
    fn the_table_is_parsed_and_only_mounts_beneath_the_root_are_nested() {
        let points = parse_mountinfo(TABLE).unwrap();
        assert_eq!(points.len(), 6);
        let nested = nested_in(&points, Path::new("/work/ws"));
        // The root's own mount (line 38) is not nested; `/work/ws-other` is
        // a sibling that merely shares a string prefix.
        assert_eq!(nested, ["back\\slash", "deep/er/mnt", "with space\ttab"]);
        assert!(nested_in(&points, Path::new("/nowhere")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_bind_mount_leads_to_the_place_it_was_made_of() {
        let table = b"21 1 8:1 / / rw - ext4 /dev/a rw\n\
            30 21 8:1 /home/me/a\\040b /srv/x rw - ext4 /dev/a rw\n\
            31 21 0:50 / /merged rw - overlay overlay rw\n";
        let place = |id, path: &str| place_in(table, id, Path::new(path));
        let first = place(21, "/home/me/a b/.checkpoints");
        assert_eq!(
            first,
            Some((b"8:1".to_vec(), "/home/me/a b/.checkpoints".into()))
        );
        assert_eq!(place(30, "/srv/x/.checkpoints"), first);
        assert_eq!(place(30, "/srv/x"), place(21, "/home/me/a b"));
        assert_ne!(place(31, "/merged/a"), place(31, "/merged/b"));
        // The table does not say: no such mount, or not a path in it.
        assert_eq!(place(32, "/srv/x"), None);
        assert_eq!(place(30, "/srv/y"), None);
    }

    #[test]
    fn a_line_that_does_not_parse_makes_the_whole_table_an_error() {
        assert!(parse_mountinfo(b"22 28 0:21 / /sys rw\n").is_err());
        assert!(parse_mountinfo(b"22 28 0:21 / relative rw - sysfs sysfs rw\n").is_err());
        assert!(parse_mountinfo(b"").unwrap().is_empty());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn there_is_no_table_to_read_off_linux_and_nothing_is_claimed() {
        // Windows mount points and junctions are reparse points the backend's
        // no-reparse open refuses; macOS has no certified backend. Neither
        // has a table, so "none found" is the honest answer here.
        assert!(nested_mounts(Path::new(".")).unwrap().is_empty());
        assert_eq!(path_is_mount_root(Path::new(".")).unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_kernel_can_refuse_to_cross_a_mount() {
        // CI and development machines are newer than Linux 5.6; the day one
        // is not, this fails and says why reclaim refuses there.
        assert!(can_refuse_to_cross_mounts());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_can_read_its_own_table() {
        // Nothing is mounted beneath a fresh scratch directory.
        let dir = std::env::temp_dir().join(format!("ckpt-fs-mounts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = checkpoint_testdir::TestDir::adopt(&dir);
        assert_eq!(nested_mounts(&dir).unwrap(), Vec::<String>::new());
    }
}
