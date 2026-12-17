//! What the recycle suites need of the system they run on, so that one test
//! says the same on Linux and on Windows.

#![allow(dead_code)]

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use super::support::World;

/// Whether `--sudo-scan` can answer for the processes of this machine that a
/// user may not look into. Windows asks the file system instead, so nothing is
/// needed there.
pub fn sudo_ok(test: &str) -> bool {
    let ok = cfg!(windows)
        || Command::new("sudo")
            .args(["-n", "true"])
            .status()
            .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

/// What Git for Windows checks out otherwise than ckpt writes it goes: a
/// checkout with CRLF, and links, of which it makes files or links as it is
/// told. (`git_converts.rs` has those.) Elsewhere nothing.
pub fn as_committed(w: &World) {
    if cfg!(windows) {
        let proj = w.proj();
        w.git(&proj, &["config", "core.eol", "lf"]);
        for link in ["main-link", "data/dangling"] {
            w.git(&proj, &["rm", "-q", "-f", link]);
        }
    }
}

/// The executable bit of `rel` in the next commit.
pub fn executable(w: &World, rel: &str, on: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if on { 0o755 } else { 0o644 };
        fs::set_permissions(w.proj().join(rel), fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(windows)]
    w.git(
        &w.proj(),
        &[
            "update-index",
            if on { "--chmod=+x" } else { "--chmod=-x" },
            rel,
        ],
    );
}

/// Which file it is (its inode or file ID) and when it was written, in
/// nanoseconds.
pub fn identity(path: &Path) -> (u128, i128) {
    let about = fs::symlink_metadata(path).unwrap();
    let written = about.modified().unwrap();
    let written = match written.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    #[cfg(unix)]
    let which = u128::from(std::os::unix::fs::MetadataExt::ino(&about));
    #[cfg(windows)]
    let which = facts(path).file_id;
    (which, written)
}

/// How many names the file has.
pub fn names_of(path: &Path) -> usize {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::nlink(&fs::metadata(path).unwrap()) as usize;
    #[cfg(windows)]
    return facts(path).links as usize;
}

/// What the file system says of the entry itself.
#[cfg(windows)]
pub fn facts(path: &Path) -> checkpoint_fs::NtfsFacts {
    let folder = checkpoint_fs::PlatformRootedDir::open(path.parent().unwrap()).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    folder.ntfs_facts(name).unwrap().expect("it is there")
}

/// A program whose working directory is `dir`, until it is dropped.
pub struct Sitting(Child);

impl Sitting {
    pub fn in_dir(dir: &Path) -> Sitting {
        let mut command = if cfg!(windows) {
            let mut ping = Command::new("ping");
            ping.args(["-n", "120", "127.0.0.1"]);
            ping
        } else {
            let mut sleep = Command::new("sleep");
            sleep.arg("120");
            sleep
        };
        let child = command.current_dir(dir).stdout(Stdio::null()).spawn();
        Sitting(child.unwrap())
    }
}

impl Drop for Sitting {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
