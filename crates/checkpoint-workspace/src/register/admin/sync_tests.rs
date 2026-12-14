//! W30, on every platform (the git and registration tests in `admin.rs` are
//! Unix-only; this one must run on Windows, where the plain open failed).

use std::path::PathBuf;

use super::files::open_dir_for_sync;

/// W30: the directory flush really runs (on Windows the plain open
/// failed, so it never did), read-only directory included.
#[test]
fn a_directory_is_opened_for_its_flush_and_flushed() {
    struct Scratch(PathBuf); // removed even when an assertion fails
    impl Drop for Scratch {
        fn drop(&mut self) {
            #[cfg(windows)] // read-only (below), or the removal fails
            let _ = std::process::Command::new("attrib")
                .arg("-R")
                .arg(&self.0)
                .status();
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    let scratch =
        Scratch(std::env::temp_dir().join(format!("ckpt-admin-sync-{}", std::process::id())));
    let dir = &scratch.0;
    std::fs::create_dir_all(dir).unwrap();
    open_dir_for_sync(dir).unwrap().sync_all().unwrap();
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(dir).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(dir, permissions).unwrap();
        open_dir_for_sync(dir).and_then(|d| d.sync_all()).unwrap();
    }
}
