//! Errno spellings for raw OS errors.
//!
//! Raw OS errors are reported with the POSIX errno spelling as their
//! code (`"ENOENT"`, `"EACCES"`, `"EIO"`, …), and cannot-tell surfaces
//! carry that spelling in `detail.code` — the cannot-tell list in
//! `docs/STORE-FORMAT.md` §7.1
//! (`EPERM EACCES EBUSY EMFILE ENFILE EAGAIN EIO ETIMEDOUT EISDIR UNKNOWN`)
//! is the law, and Rust `ErrorKind` debug names (`"PermissionDenied"`) are
//! the WRONG bytes. This module is the one mapping, owned here so no crate
//! grows a second table.
//!
//! Mapping strategy: `raw_os_error()` (the authoritative errno number on
//! Linux) first, `ErrorKind` as the fallback for errors constructed without
//! an OS source. Anything unrecognized spells `"UNKNOWN"` — which is itself
//! in the cannot-tell vocabulary, so uncertainty degrades honestly.

use std::io::ErrorKind;

/// The errno spelling for `err`: `"ENOENT"`, `"EACCES"`, `"EIO"`, …,
/// `"UNKNOWN"` when nothing matches.
pub fn os_code(err: &std::io::Error) -> String {
    errno_spelling(err).to_string()
}

/// The static spelling table, so [`crate::CheckpointError::io`] can use the
/// spelling as its `&'static str` code.
pub(crate) fn errno_spelling(err: &std::io::Error) -> &'static str {
    if let Some(code) = err.raw_os_error() {
        // PLATFORM-AWARE: raw_os_error numbers
        // are NOT cross-platform — 32 is POSIX EPIPE on Linux but
        // ERROR_SHARING_VIOLATION on Windows. Each platform carries its own
        // table; colliding numeric values must never silently swap meanings.
        #[cfg(windows)]
        return win32_spelling(code);
        #[cfg(not(windows))]
        return unix_spelling(code);
    }
    // No OS source (a hand-constructed io::Error): fall back to the kind.
    // Only STABLE ErrorKind variants are matched here; the newer ones
    // (IsADirectory, ReadOnlyFilesystem, StorageFull, …) are unstable on
    // this toolchain — and real OS-sourced errors reach their platform's
    // raw-code table above.
    #[allow(unreachable_patterns)]
    match err.kind() {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::ConnectionRefused => "ECONNREFUSED",
        ErrorKind::ConnectionReset => "ECONNRESET",
        ErrorKind::ConnectionAborted => "ECONNABORTED",
        ErrorKind::NotConnected => "ENOTCONN",
        ErrorKind::AddrInUse => "EADDRINUSE",
        ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
        ErrorKind::BrokenPipe => "EPIPE",
        ErrorKind::AlreadyExists => "EEXIST",
        ErrorKind::WouldBlock => "EAGAIN",
        ErrorKind::InvalidInput | ErrorKind::InvalidData => "EINVAL",
        ErrorKind::TimedOut => "ETIMEDOUT",
        ErrorKind::Interrupted => "EINTR",
        ErrorKind::OutOfMemory => "ENOMEM",
        // WriteZero, UnexpectedEof, Unsupported, HostUnreachable,
        // NetworkUnreachable, NetworkDown, and anything Rust adds later: no
        // honest errno spelling exists here, and UNKNOWN is in the
        // cannot-tell vocabulary by design.
        _ => "UNKNOWN",
    }
}

/// Linux/POSIX errno-number table.
#[cfg(not(any(windows, target_os = "macos")))]
fn unix_spelling(errno: i32) -> &'static str {
    match errno {
        1 => "EPERM",
        2 => "ENOENT",
        4 => "EINTR",
        5 => "EIO",
        6 => "ENXIO",
        7 => "E2BIG",
        9 => "EBADF",
        11 => "EAGAIN",
        12 => "ENOMEM",
        13 => "EACCES",
        14 => "EFAULT",
        16 => "EBUSY",
        17 => "EEXIST",
        18 => "EXDEV",
        19 => "ENODEV",
        20 => "ENOTDIR",
        21 => "EISDIR",
        22 => "EINVAL",
        23 => "ENFILE",
        24 => "EMFILE",
        26 => "ETXTBSY",
        27 => "EFBIG",
        28 => "ENOSPC",
        29 => "ESPIPE",
        30 => "EROFS",
        31 => "EMLINK",
        32 => "EPIPE",
        34 => "ERANGE",
        35 => "EDEADLK",
        36 => "ENAMETOOLONG",
        39 => "ENOTEMPTY",
        40 => "ELOOP",
        95 => "EOPNOTSUPP",
        98 => "EADDRINUSE",
        99 => "EADDRNOTAVAIL",
        100 => "ENETDOWN",
        101 => "ENETUNREACH",
        103 => "ECONNABORTED",
        104 => "ECONNRESET",
        107 => "ENOTCONN",
        110 => "ETIMEDOUT",
        111 => "ECONNREFUSED",
        113 => "EHOSTUNREACH",
        115 => "EINPROGRESS",
        116 => "ESTALE",
        122 => "EDQUOT",
        _ => "UNKNOWN",
    }
}

/// Darwin errno-number table. The numbers are BSD's, not Linux's: 35 is
/// EAGAIN here (EDEADLK on Linux), 11 is EDEADLK, 66 is ENOTEMPTY (39 on
/// Linux). Using the Linux table on macOS would spell a transient EAGAIN as
/// EDEADLK, which is outside the cannot-tell vocabulary.
#[cfg(target_os = "macos")]
fn unix_spelling(errno: i32) -> &'static str {
    match errno {
        1 => "EPERM",
        2 => "ENOENT",
        4 => "EINTR",
        5 => "EIO",
        6 => "ENXIO",
        7 => "E2BIG",
        9 => "EBADF",
        11 => "EDEADLK",
        12 => "ENOMEM",
        13 => "EACCES",
        14 => "EFAULT",
        16 => "EBUSY",
        17 => "EEXIST",
        18 => "EXDEV",
        19 => "ENODEV",
        20 => "ENOTDIR",
        21 => "EISDIR",
        22 => "EINVAL",
        23 => "ENFILE",
        24 => "EMFILE",
        26 => "ETXTBSY",
        27 => "EFBIG",
        28 => "ENOSPC",
        29 => "ESPIPE",
        30 => "EROFS",
        31 => "EMLINK",
        32 => "EPIPE",
        34 => "ERANGE",
        35 => "EAGAIN",
        36 => "EINPROGRESS",
        45 => "ENOTSUP",
        48 => "EADDRINUSE",
        49 => "EADDRNOTAVAIL",
        50 => "ENETDOWN",
        51 => "ENETUNREACH",
        53 => "ECONNABORTED",
        54 => "ECONNRESET",
        57 => "ENOTCONN",
        60 => "ETIMEDOUT",
        61 => "ECONNREFUSED",
        62 => "ELOOP",
        63 => "ENAMETOOLONG",
        65 => "EHOSTUNREACH",
        66 => "ENOTEMPTY",
        69 => "EDQUOT",
        70 => "ESTALE",
        92 => "EILSEQ",
        102 => "EOPNOTSUPP",
        _ => "UNKNOWN",
    }
}

/// Win32 code spellings (cfg(windows) only). Follows the Microsoft CRT
/// `dosmaperr` doctrine where the C runtime defines an errno equivalence:
/// ERROR_ACCESS_DENIED(5) AND ERROR_SHARING_VIOLATION(32) both map to
/// EACCES (the access family they ARE), ERROR_FILE_EXISTS(80)/
/// ERROR_ALREADY_EXISTS(183) to EEXIST. POSIX names are therefore reached
/// by DOCUMENTED EQUIVALENCE, never by numeric collision — a sharing
/// conflict can no longer read as EPIPE merely because Win32 reuses 32.
#[cfg(windows)]
fn win32_spelling(code: i32) -> &'static str {
    match code {
        2 | 3 => "ENOENT", // ERROR_FILE_NOT_FOUND / ERROR_PATH_NOT_FOUND
        5 => "EACCES",     // ERROR_ACCESS_DENIED (dosmaperr)
        32 => "EACCES",    // ERROR_SHARING_VIOLATION (dosmaperr)
        33 => "EACCES",    // ERROR_LOCK_VIOLATION (dosmaperr)
        80 => "EEXIST",    // ERROR_FILE_EXISTS (dosmaperr)
        87 => "EINVAL",    // ERROR_INVALID_PARAMETER
        // ERROR_INVALID_NAME (also STATUS_OBJECT_NAME_INVALID, 0xC0000033, through
        // RtlNtStatusToDosError) and ERROR_BAD_PATHNAME: a name NTFS will not create
        // (`a|b`, `a?`, a control character). Spelled UNKNOWN until PR #3 review F2.
        123 | 161 => "EINVAL",
        // ERROR_BAD_LENGTH: STATUS_INFO_LENGTH_MISMATCH through RtlNtStatusToDosError, a
        // request the kernel found too short. Our bug, but still an invalid argument, not
        // an unknown failure.
        24 => "EINVAL",
        39 | 112 => "ENOSPC", // ERROR_HANDLE_DISK_FULL / ERROR_DISK_FULL (dosmaperr)
        267 => "ENOTDIR",     // ERROR_DIRECTORY: a file used as a directory, which is also
        // what the filesystem backend reports for a wrong type
        1314 => "EPERM", // ERROR_PRIVILEGE_NOT_HELD (symbolic links without the privilege)
        145 => "ENOTEMPTY", // ERROR_DIR_NOT_EMPTY (dosmaperr)
        183 => "EEXIST", // ERROR_ALREADY_EXISTS (dosmaperr)
        206 => "ENAMETOOLONG", // ERROR_FILENAME_EXCED_RANGE
        _ => "UNKNOWN",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unsupported_operation_uses_the_platform_errno() {
        #[cfg(target_os = "linux")]
        let pairs = [(95, "EOPNOTSUPP")];
        #[cfg(target_os = "macos")]
        let pairs = [(45, "ENOTSUP"), (102, "EOPNOTSUPP")];
        for (errno, name) in pairs {
            assert_eq!(os_code(&std::io::Error::from_raw_os_error(errno)), name);
        }
    }
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn tempdir(tag: &str) -> checkpoint_testdir::TestDir {
        let dir = std::env::temp_dir().join(format!(
            "checkpoint-format-oscode-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        checkpoint_testdir::TestDir::adopt(dir)
    }

    #[test]
    fn enoent_from_a_real_missing_file() {
        let err = fs::read(tempdir("enoent").join("missing")).unwrap_err();
        assert_eq!(os_code(&err), "ENOENT");
    }

    // Windows refuses a write over a directory with ERROR_ACCESS_DENIED, which
    // is EACCES there (see the win32 table); EISDIR is the POSIX spelling.
    #[cfg(unix)]
    #[test]
    fn eisdir_from_writing_over_a_directory() {
        let dir = tempdir("eisdir");
        let err = fs::write(&dir, b"x").unwrap_err();
        assert_eq!(os_code(&err), "EISDIR");
    }

    // `file/child`: POSIX says ENOTDIR; Windows says ERROR_PATH_NOT_FOUND
    // (ENOENT). The Windows twin below uses the form Windows does call a
    // not-a-directory error: a trailing separator on a file.
    #[cfg(unix)]
    #[test]
    fn enotdir_from_a_file_used_as_a_directory() {
        let dir = tempdir("enotdir");
        let file = dir.join("afile");
        fs::write(&file, b"x").unwrap();
        let err = fs::read(file.join("child")).unwrap_err();
        assert_eq!(os_code(&err), "ENOTDIR");
    }

    // PR #3 review F2: a restore that reached a name NTFS cannot create
    // failed as "UNKNOWN: rename failed". Real OS errors, not numbers made up.
    #[cfg(windows)]
    #[test]
    fn windows_spells_an_invalid_name_as_einval_not_unknown() {
        let dir = tempdir("invalid-name-win");
        for bad in ["a|b", "a?b", "a*b", "a<b", "a\"b"] {
            let err = fs::write(dir.join(bad), b"x").unwrap_err();
            assert_eq!(err.raw_os_error(), Some(123), "{bad}");
            assert_eq!(os_code(&err), "EINVAL", "{bad}");
        }
        assert_eq!(os_code(&std::io::Error::from_raw_os_error(161)), "EINVAL");
        // ERROR_BAD_LENGTH (STATUS_INFO_LENGTH_MISMATCH), PR #3 review 2 item 1.
        assert_eq!(os_code(&std::io::Error::from_raw_os_error(24)), "EINVAL");
    }

    #[cfg(windows)]
    #[test]
    fn windows_spells_a_trailing_separator_on_a_file_as_enotdir() {
        let dir = tempdir("enotdir-win");
        let file = dir.join("afile");
        fs::write(&file, b"x").unwrap();
        let with_separator = format!("{}\\", file.display());
        let err = fs::read(with_separator).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(267));
        assert_eq!(os_code(&err), "ENOTDIR");
        // And a write over a directory is the access family, not EISDIR.
        let err = fs::write(&dir, b"x").unwrap_err();
        assert_eq!(os_code(&err), "EACCES");
    }

    #[cfg(windows)]
    #[test]
    fn windows_privilege_and_disk_full_codes_have_spellings() {
        assert_eq!(os_code(&std::io::Error::from_raw_os_error(1314)), "EPERM");
        assert_eq!(os_code(&std::io::Error::from_raw_os_error(112)), "ENOSPC");
    }

    #[cfg(unix)]
    #[test]
    fn eacces_from_a_permission_denied_file() {
        let dir = tempdir("eacces");
        let file = dir.join("locked");
        fs::write(&file, b"x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        match fs::read(&file) {
            Err(err) => assert_eq!(os_code(&err), "EACCES"),
            Ok(_) => {
                // Root ignores mode bits: the EACCES path cannot be
                // exercised in this environment.
                eprintln!(
                    "WARNING: EACCES test skipped — running with privileges that bypass file modes"
                );
            }
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn eexist_and_enotempty() {
        let dir = tempdir("eexist");
        let file = dir.join("x");
        fs::write(&file, b"x").unwrap();
        let err = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
            .unwrap_err();
        assert_eq!(os_code(&err), "EEXIST");
        let err = fs::remove_dir(&dir).unwrap_err();
        assert_eq!(os_code(&err), "ENOTEMPTY");
    }

    /// The table is per platform because errno numbers are: this one is the
    /// Darwin table (the test for it can only run where it is compiled).
    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_numbers_are_not_linux_numbers() {
        assert_eq!(unix_spelling(35), "EAGAIN");
        assert_eq!(unix_spelling(11), "EDEADLK");
        assert_eq!(unix_spelling(66), "ENOTEMPTY");
        assert_eq!(unix_spelling(60), "ETIMEDOUT");
    }

    #[test]
    fn kind_fallback_without_os_source() {
        let err = std::io::Error::new(ErrorKind::NotFound, "synthetic");
        assert_eq!(os_code(&err), "ENOENT");
        let err = std::io::Error::new(ErrorKind::PermissionDenied, "synthetic");
        assert_eq!(os_code(&err), "EACCES");
        let err = std::io::Error::new(ErrorKind::TimedOut, "synthetic");
        assert_eq!(os_code(&err), "ETIMEDOUT");
        let err = std::io::Error::new(ErrorKind::WriteZero, "synthetic");
        assert_eq!(os_code(&err), "UNKNOWN");
    }

    #[test]
    #[cfg(not(windows))] // POSIX raw numbers; the win32 twin is below
    fn cannot_tell_vocabulary_is_covered() {
        // STORE-FORMAT.md §7.1: EPERM EACCES EBUSY EMFILE ENFILE EAGAIN EIO
        // ETIMEDOUT EISDIR UNKNOWN — every one reachable through the table.
        // The numbers are the platform's own (they differ on macOS).
        #[cfg(target_os = "macos")]
        let (eagain, etimedout) = (35, 60);
        #[cfg(not(target_os = "macos"))]
        let (eagain, etimedout) = (11, 110);
        for (errno, spelling) in [
            (1, "EPERM"),
            (13, "EACCES"),
            (16, "EBUSY"),
            (24, "EMFILE"),
            (23, "ENFILE"),
            (eagain, "EAGAIN"),
            (5, "EIO"),
            (etimedout, "ETIMEDOUT"),
            (21, "EISDIR"),
        ] {
            let err = std::io::Error::from_raw_os_error(errno);
            assert_eq!(os_code(&err), spelling, "errno {errno}");
        }
        let err = std::io::Error::from_raw_os_error(4999);
        assert_eq!(os_code(&err), "UNKNOWN");
    }

    #[test]
    #[cfg(windows)] // PLATFORM-AWARE twin (review F5): Win32 codes resolve
                    // through dosmaperr doctrine, never by numeric collision with POSIX.
    fn win32_raw_codes_resolve_through_the_dosmaperr_doctrine() {
        use super::os_code;
        // ERROR_SHARING_VIOLATION(32) -> EACCES (NOT POSIX EPIPE).
        assert_eq!(os_code(&std::io::Error::from_raw_os_error(32)), "EACCES");
        // ERROR_ACCESS_DENIED(5) -> EACCES (the access family it IS).
        assert_eq!(os_code(&std::io::Error::from_raw_os_error(5)), "EACCES");
        // ERROR_FILE_EXISTS(80) / ERROR_ALREADY_EXISTS(183) -> EEXIST.
        for code in [80, 183] {
            assert_eq!(
                os_code(&std::io::Error::from_raw_os_error(code)),
                "EEXIST",
                "code {code}"
            );
        }
        // Nothing mapping: honest UNKNOWN, never a borrowed POSIX word.
        assert_eq!(os_code(&std::io::Error::from_raw_os_error(4999)), "UNKNOWN");
    }
}
