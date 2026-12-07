use super::*;
use std::ffi::OsString;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard(Vec<(&'static str, Option<OsString>)>);

impl EnvGuard {
    fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for &(key, value) in pairs {
            saved.push((key, std::env::var_os(key)));
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        EnvGuard(saved)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, prior) in self.0.drain(..).rev() {
            match prior {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
#[should_panic(expected = "unknown crash point:")]
fn unknown_crash_point_always_panics() {
    crash_point("nonexistent:crash-point");
}

#[test]
#[should_panic(expected = "unknown pause point:")]
fn unknown_pause_point_always_panics() {
    pause_point("nonexistent:pause-point");
}

#[test]
fn env_hooks_obey_test_seams_feature_gate() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _guard = EnvGuard::set(&[
        ("CHECKPOINT_RS_NOW_MS", Some("1234567890")),
        ("CHECKPOINT_ALLOW_CRASH_POINTS", Some("1")),
        (
            "CHECKPOINT_CRASH_AT",
            Some("save:record-written-head-unmoved"),
        ),
        ("CHECKPOINT_ALLOW_PAUSE_POINTS", Some("1")),
        ("CHECKPOINT_PAUSE_AT", Some("fork:under-lock-pre-create")),
        ("CHECKPOINT_PAUSE_RELEASE", None),
        ("CHECKPOINT_TEST_BOOT_ID", Some("boot-test-1")),
        ("CHECKPOINT_ALLOW_TEST_HOOKS", Some("1")),
        ("CHECKPOINT_RS_FORCE_WIN32_ERROR", Some("posix-unlink=50")),
        ("CHECKPOINT_RS_PASSWD_FILE", Some("/tmp/fake-passwd")),
    ]);

    #[cfg(feature = "test-seams")]
    {
        assert_eq!(test_now_ms(), Some(1_234_567_890.0));
        assert!(crash_points_armed());
        assert!(seams_armed());
        assert_eq!(test_boot_id().as_deref(), Some("boot-test-1"));
        assert_eq!(forced_win32_error("posix-unlink"), Some(50));
        assert_eq!(forced_win32_error("posix-rename"), None);
        assert_eq!(
            test_passwd_file(),
            Some(std::path::PathBuf::from("/tmp/fake-passwd"))
        );
        std::env::set_var("CHECKPOINT_RS_NOW_MS", "not-a-number");
        assert!(test_now_ms().is_some_and(f64::is_nan));
        std::env::remove_var("CHECKPOINT_ALLOW_TEST_HOOKS");
        assert_eq!(forced_win32_error("posix-unlink"), None);
        assert_eq!(test_passwd_file(), None);
    }

    #[cfg(not(feature = "test-seams"))]
    {
        assert_eq!(test_now_ms(), None);
        assert!(!crash_points_armed());
        assert!(!seams_armed());
        assert_eq!(test_boot_id(), None);
        assert_eq!(forced_win32_error("posix-unlink"), None);
        assert_eq!(test_passwd_file(), None);
        // Armed env vars must be completely inert without `test-seams`.
        crash_point("save:record-written-head-unmoved");
        pause_point("fork:under-lock-pre-create");
    }
}
