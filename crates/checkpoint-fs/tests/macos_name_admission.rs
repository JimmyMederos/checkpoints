//! The kernel's name refusals on the APFS volume selected by staged CI.
#![cfg(target_os = "macos")]

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("ckpt-apfs-name-{tag}-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn assert_creation_refused(&self, name: &OsStr, errno: rustix::io::Errno, spelling: &str) {
        let err = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.0.join(name))
            .expect_err("APFS unexpectedly accepted the name");
        assert_eq!(err.raw_os_error(), Some(errno.raw_os_error()), "{err}");
        assert_eq!(checkpoint_format::os_code(&err), spelling);
        assert_eq!(std::fs::read_dir(&self.0).unwrap().count(), 0);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn apfs_refuses_raw_invalid_utf8() {
    let scratch = Scratch::new("invalid");
    for bytes in [b"parent-\xff", b"output-\xff", b"cwd-\xff".as_slice()] {
        let name = OsString::from_vec(bytes.to_vec());
        scratch.assert_creation_refused(&name, rustix::io::Errno::ILSEQ, "EILSEQ");
    }
}

#[test]
fn apfs_refuses_a_valid_unicode_name_over_its_limit() {
    let scratch = Scratch::new("length");
    let name = "é".repeat(256);
    scratch.assert_creation_refused(
        OsStr::new(&name),
        rustix::io::Errno::NAMETOOLONG,
        "ENAMETOOLONG",
    );
    let root = checkpoint_fs::StdRootedDir::open(&scratch.0).unwrap();
    let error = root
        .apfs_name_policy()
        .unwrap()
        .component_key(&name)
        .unwrap_err();
    assert_eq!(error.code, "fs/apfs-name-unwritable");
}
