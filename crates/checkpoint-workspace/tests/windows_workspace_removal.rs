//! Workspace removal on Windows against what another program holds (DESIGN
//! review round 2, B4(a)) and against a reparse point that is not a link
//! (B6b). Real handles, a real mapping, a real reparse point; the fixtures
//! need the system calls std does not have, so this is an integration test
//! (the library forbids unsafe code).

#![cfg(windows)]

use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use checkpoint_fs::PlatformRootedDir;
use checkpoint_workspace::reclaim::delete::{remove_contents, remove_known, Known};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_WRITE, PAGE_READWRITE,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let path = std::env::temp_dir().join(format!(
            "ckpt-ws-held-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn contents_removed(tree: &Path) -> Result<(), checkpoint_format::CheckpointError> {
    let dir = PlatformRootedDir::open(tree).unwrap();
    remove_contents(&dir, &mut |_| {}).map(drop)
}

/// A program holding a file open for writing and sharing everything
/// (read, write AND delete) keeps it: the removal opens the file denying
/// writers before it marks it, and that open fails. It used to open with full
/// sharing, so the delete went through and the program wrote on into an
/// unlinked file.
#[test]
fn a_writer_that_shares_everything_keeps_its_file() {
    let scratch = Scratch::new("writer");
    let tree = scratch.0.join("tree");
    std::fs::create_dir_all(tree.join("target")).unwrap();
    let held = tree.join("target").join("out.bin");
    std::fs::write(&held, b"before").unwrap();
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(7)
        .open(&held)
        .unwrap();

    let refused = contents_removed(&tree).unwrap_err();
    assert!(
        std::fs::metadata(&held).is_ok(),
        "the held file was deleted under its writer ({}: {})",
        refused.code,
        refused.message
    );
    assert_eq!(refused.code, "ws/delete-failed", "{}", refused.message);
    drop(writer);
    assert_eq!(std::fs::read(&held).unwrap(), b"before");
    // Once the writer is gone, it goes.
    contents_removed(&tree).unwrap();
    assert!(!tree.join("target").exists());
}

/// A writable mapping whose file and mapping handles are both closed (a
/// program writing through memory) is a writer too: refused, kept.
#[test]
fn a_writable_mapping_with_its_handles_closed_keeps_its_file() {
    let scratch = Scratch::new("mapping");
    let tree = scratch.0.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let mapped = tree.join("mapped.bin");
    std::fs::write(&mapped, [0u8; 4096]).unwrap();
    let view = {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&mapped)
            .unwrap();
        // SAFETY: a mapping of a live file handle, closed right after the view
        // is made; the view is unmapped below.
        unsafe {
            let mapping = CreateFileMappingW(
                file.as_raw_handle() as HANDLE,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                0,
                std::ptr::null(),
            );
            assert!(!mapping.is_null(), "{}", std::io::Error::last_os_error());
            let view = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 0);
            assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
            CloseHandle(mapping);
            view
        }
    };

    let refused = contents_removed(&tree);
    let still_there = std::fs::metadata(&mapped).is_ok();
    // SAFETY: the view made above, unmapped once.
    unsafe { UnmapViewOfFile(view) };
    let refused = refused.expect_err("a file mapped for writing was deleted");
    assert!(still_there);
    assert_eq!(refused.code, "ws/delete-failed", "{}", refused.message);
    contents_removed(&tree).unwrap();
    assert!(!mapped.exists());
}

/// `FSCTL_SET_REPARSE_POINT`.
const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00a4;
/// `FSCTL_DELETE_REPARSE_POINT`.
const FSCTL_DELETE_REPARSE_POINT: u32 = 0x0009_00ac;
/// A third-party tag (not Microsoft's, not a name surrogate): what a backup
/// agent's or a sync engine's placeholder looks like to anyone but its own
/// filter.
const FOREIGN_TAG: u32 = 0x0000_c0de;
/// The same with the directory bit, which lets a folder that carries the
/// tag hold entries (as a cloud files folder's tag does).
const FOREIGN_DIR_TAG: u32 = 0x1000_c0de;

/// Give the file at `path` a reparse point with `FOREIGN_TAG`.
fn set_foreign_reparse_point(path: &Path) {
    foreign_reparse_point(path, FOREIGN_TAG, FSCTL_SET_REPARSE_POINT);
}

/// Set or delete (`control`) the reparse point `tag` of the entry at `path`
/// (`REPARSE_GUID_DATA_BUFFER`, no data).
fn foreign_reparse_point(path: &Path, tag: u32, control: u32) {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .unwrap();
    // ReparseTag (u32), ReparseDataLength (u16), Reserved (u16), ReparseGuid
    // (16 bytes), then the data (none).
    let mut buffer = Vec::new();
    buffer.extend_from_slice(&tag.to_le_bytes());
    buffer.extend_from_slice(&0u16.to_le_bytes());
    buffer.extend_from_slice(&0u16.to_le_bytes());
    buffer.extend_from_slice(&[0x5a; 16]);
    let mut returned = 0u32;
    // SAFETY: `buffer` is a live input buffer of the length passed; no output.
    let ok = unsafe {
        windows_sys::Win32::System::IO::DeviceIoControl(
            file.as_raw_handle() as HANDLE,
            control,
            buffer.as_ptr().cast(),
            buffer.len() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
}

/// B6b: a reparse point that is not a link (here a third-party tag; a cloud
/// files placeholder, WOF and dedup are the same to the removal) is not
/// unlinked: it is the entry itself, and for a cloud placeholder the delete
/// reaches the cloud. It used to be unlinked like any file.
#[test]
fn a_reparse_point_that_is_not_a_link_is_refused_and_kept() {
    let scratch = Scratch::new("reparse");
    let tree = scratch.0.join("tree");
    std::fs::create_dir_all(tree.join("node_modules")).unwrap();
    let placeholder = tree.join("node_modules").join("placeholder.bin");
    std::fs::write(&placeholder, b"").unwrap();
    set_foreign_reparse_point(&placeholder);

    let refused = contents_removed(&tree).unwrap_err();
    assert!(
        std::fs::symlink_metadata(&placeholder).is_ok(),
        "the reparse point was deleted ({}: {})",
        refused.code,
        refused.message
    );
    assert_eq!(
        refused.code, "fs/reparse-point-refused",
        "{}",
        refused.message
    );
    assert!(
        refused.message.contains("0x0000c0de"),
        "{}",
        refused.message
    );
    // std removes it (as the link-like entry it opens), so the scratch goes.
    std::fs::remove_file(&placeholder).unwrap();
}

/// B6b for a FOLDER that is a reparse point other than a link (a cloud files
/// folder is one): refused and kept with what it holds, met inside the tree
/// and as the very top of what is removed, for disposable contents and for a
/// workspace tree alike. The top's direct files used to go first.
#[test]
fn a_folder_that_is_a_foreign_reparse_point_is_refused_as_child_and_as_top() {
    let scratch = Scratch::new("reparse-dir");
    let tree = scratch.0.join("tree");
    let folder = tree.join("target").join("placeholder");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("kept.txt"), b"kept").unwrap();
    foreign_reparse_point(&folder, FOREIGN_DIR_TAG, FSCTL_SET_REPARSE_POINT);

    let as_child = contents_removed(&tree);
    let as_known_child = PlatformRootedDir::open(&tree)
        .and_then(|dir| remove_known(&dir, &Known::default(), &mut |_| {}))
        .map(drop);
    // The top, opened as the callers open it: a child of a held folder.
    let top = PlatformRootedDir::open(&tree.join("target"))
        .and_then(|parent| parent.open_child_root("placeholder"));
    let (as_top, as_known_top) = match &top {
        Ok(dir) => (
            remove_contents(dir, &mut |_| {}).map(drop),
            remove_known(dir, &Known::default(), &mut |_| {}).map(drop),
        ),
        Err(err) => panic!("the folder could not be opened: {}", err.message),
    };
    drop(top);
    foreign_reparse_point(&folder, FOREIGN_DIR_TAG, FSCTL_DELETE_REPARSE_POINT);

    assert_eq!(std::fs::read(folder.join("kept.txt")).unwrap(), b"kept");
    for (what, refused, code) in [
        ("child of contents", as_child, "fs/reparse-point-refused"),
        // In project data no rescue can hold it: it stops there already.
        ("child of a tree", as_known_child, "ws/changed-after-verify"),
        ("top of contents", as_top, "fs/reparse-point-refused"),
        ("top of a tree", as_known_top, "fs/reparse-point-refused"),
    ] {
        let refused = refused.expect_err(what);
        assert_eq!(refused.code, code, "{what}: {}", refused.message);
    }
    // A folder again, it goes.
    contents_removed(&tree).unwrap();
    assert!(!tree.join("target").exists());
}
