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
        let _ = checkpoint_testdir::remove_tree(&self.0);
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

#[test]
fn apfs_checks_the_ascii_component_bound() {
    let scratch = Scratch::new("ascii-bound");
    let over = "x".repeat(256);
    scratch.assert_creation_refused(
        OsStr::new(&over),
        rustix::io::Errno::NAMETOOLONG,
        "ENAMETOOLONG",
    );
    let at = "x".repeat(255);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(scratch.0.join(&at))
        .expect("APFS accepts a 255-byte ASCII component");
    let root = checkpoint_fs::StdRootedDir::open(&scratch.0).unwrap();
    let policy = root.apfs_name_policy().unwrap();
    assert!(policy.component_key(&at).is_ok());
    assert_eq!(
        policy.component_key(&over).unwrap_err().code,
        "fs/apfs-name-unwritable"
    );
}

#[test]
fn apfs_checks_multibyte_names_around_the_policy_byte_bound() {
    let scratch = Scratch::new("multibyte-bound");
    let below = "é".repeat(127);
    let above = "é".repeat(128);
    assert_eq!((below.len(), above.len()), (254, 256));
    let create = |name: &str| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(scratch.0.join(name))
    };
    create(&below).expect("APFS accepts the 254-byte component");
    match create(&above) {
        Ok(_) => {
            println!("APFS accepted 128 copies of é (256 UTF-8 bytes); ckpt retains its conservative byte bound");
            assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 2);
        }
        Err(error) => {
            assert_eq!(
                error.raw_os_error(),
                Some(rustix::io::Errno::NAMETOOLONG.raw_os_error())
            );
            assert_eq!(checkpoint_format::os_code(&error), "ENAMETOOLONG");
            println!("APFS refused 128 copies of é (256 UTF-8 bytes) with ENAMETOOLONG");
            assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 1);
        }
    }
    let root = checkpoint_fs::StdRootedDir::open(&scratch.0).unwrap();
    let policy = root.apfs_name_policy().unwrap();
    assert!(policy.component_key(&below).is_ok());
    assert_eq!(
        policy.component_key(&above).unwrap_err().code,
        "fs/apfs-name-unwritable"
    );
}
