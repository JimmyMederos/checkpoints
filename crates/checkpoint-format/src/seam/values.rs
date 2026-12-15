//! The test-only values: limits, errors and facts that a test sets through the
//! environment. Each is gated, and compiled only under `test-seams`.

#[cfg(feature = "test-seams")]
use super::crash_points_armed;

/// Test-only GC receipt cap (`CHECKPOINT_RS_TEST_GC_RECEIPT_LIMIT`, bytes,
/// gated behind `CHECKPOINT_ALLOW_CRASH_POINTS=1`), so crash tests can force a
/// bounded sweep on a small store. Compiled only under `test-seams`; callers
/// may only lower the real cap with it.
pub fn test_gc_receipt_limit() -> Option<usize> {
    #[cfg(feature = "test-seams")]
    {
        if crash_points_armed() {
            return std::env::var("CHECKPOINT_RS_TEST_GC_RECEIPT_LIMIT")
                .ok()
                .and_then(|text| text.trim().parse().ok());
        }
    }
    None
}

/// Test-only limit on how long a Windows file system call may wait for
/// another program (`CHECKPOINT_TEST_WAIT_LIMIT_MS`, gated behind
/// `CHECKPOINT_ALLOW_TEST_HOOKS=1`). Compiled only under `test-seams`.
pub fn test_wait_limit_ms() -> Option<u64> {
    #[cfg(feature = "test-seams")]
    {
        if std::env::var_os("CHECKPOINT_ALLOW_TEST_HOOKS").is_some_and(|gate| gate == "1") {
            return std::env::var("CHECKPOINT_TEST_WAIT_LIMIT_MS")
                .ok()
                .and_then(|text| text.trim().parse().ok());
        }
    }
    None
}

/// Test-only boot-id override (`CHECKPOINT_TEST_BOOT_ID`, gated behind
/// `CHECKPOINT_ALLOW_CRASH_POINTS=1`). Compiled only under `test-seams`.
pub fn test_boot_id() -> Option<String> {
    #[cfg(feature = "test-seams")]
    {
        if crash_points_armed() {
            return std::env::var("CHECKPOINT_TEST_BOOT_ID").ok();
        }
    }
    None
}

/// Test-only Windows fallback hook (`CHECKPOINT_RS_FORCE_WIN32_ERROR=<op>=<code>`,
/// gated behind `CHECKPOINT_ALLOW_TEST_HOOKS=1`). Compiled only under
/// `test-seams`.
pub fn forced_win32_error(op: &str) -> Option<i32> {
    #[cfg(feature = "test-seams")]
    {
        if std::env::var_os("CHECKPOINT_ALLOW_TEST_HOOKS").is_none_or(|gate| gate != "1") {
            return None;
        }
        let spec = std::env::var("CHECKPOINT_RS_FORCE_WIN32_ERROR").ok()?;
        let (name, code) = spec.split_once('=')?;
        if name != op {
            return None;
        }
        code.parse().ok()
    }
    #[cfg(not(feature = "test-seams"))]
    {
        let _ = op;
        None
    }
}

/// Test-only stand-in for a cloud placeholder that shows no reparse tag,
/// which only a file system filter can make: with
/// `CHECKPOINT_TEST_OFFLINE_IS_RECALLED=1`, gated behind
/// `CHECKPOINT_ALLOW_TEST_HOOKS=1`, an entry with FILE_ATTRIBUTE_OFFLINE
/// (which any program can set) reads as FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.
/// It can only make a removal refuse. Compiled only under `test-seams`.
pub fn recalled_for_test(attributes: u32) -> u32 {
    #[cfg(feature = "test-seams")]
    {
        const OFFLINE: u32 = 0x1000;
        const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
        let on = |name| std::env::var_os(name).is_some_and(|value| value == "1");
        if attributes & OFFLINE != 0
            && on("CHECKPOINT_ALLOW_TEST_HOOKS")
            && on("CHECKPOINT_TEST_OFFLINE_IS_RECALLED")
        {
            return attributes | RECALL_ON_DATA_ACCESS;
        }
    }
    attributes
}

/// Test-only account-database override (`CHECKPOINT_RS_PASSWD_FILE`, gated
/// behind `CHECKPOINT_ALLOW_TEST_HOOKS=1`). Compiled only under `test-seams`.
pub fn test_passwd_file() -> Option<std::path::PathBuf> {
    #[cfg(feature = "test-seams")]
    {
        let enabled = std::env::var_os("CHECKPOINT_ALLOW_TEST_HOOKS").is_some_and(|v| v == "1");
        match std::env::var_os("CHECKPOINT_RS_PASSWD_FILE") {
            Some(path) if enabled => Some(std::path::PathBuf::from(path)),
            _ => None,
        }
    }
    #[cfg(not(feature = "test-seams"))]
    {
        None
    }
}
