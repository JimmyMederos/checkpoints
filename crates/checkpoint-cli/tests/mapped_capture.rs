//! Real dirty-page writes made BEFORE a command, not concurrent capture.
//! The file's full stat stamp is unchanged; only reading its bytes can tell.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
use std::path::Path;
use std::time::Duration;
use ws_sandbox::{int, json, text, Out, Sandbox};

struct Mapped {
    ptr: *mut u8,
    file: fs::File,
}

unsafe extern "C" {
    fn mmap(
        addr: *mut std::ffi::c_void,
        len: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
}

impl Mapped {
    fn new(path: &Path) -> Self {
        fs::write(path, vec![b'A'; 8192]).unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        // SAFETY: live writable file, shared mapping of exactly its length.
        let ptr = unsafe { mmap(std::ptr::null_mut(), 8192, 3, 1, file.as_raw_fd(), 0) };
        assert_ne!(ptr as isize, -1, "mmap failed");
        // Dirty this page before the first save, then age beyond the cache's
        // racy margin. A second write to the dirty page does not move times.
        unsafe { std::ptr::write_volatile(ptr, b'B') };
        std::thread::sleep(Duration::from_millis(2600));
        Self { ptr, file }
    }

    fn edit_without_stat_change(&self) {
        let stamp = || {
            let m = self.file.metadata().unwrap();
            (
                m.dev(),
                m.ino(),
                m.len(),
                m.mode(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        let before = stamp();
        // SAFETY: offset 100 is inside the live writable 8192-byte mapping.
        unsafe { std::ptr::write_volatile(self.ptr.add(100), b'Z') };
        assert_eq!(stamp(), before, "fixture must exercise unchanged metadata");
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: this object owns precisely this live mapping.
        unsafe { munmap(self.ptr, 8192) };
    }
}

fn ok(out: Out) -> Out {
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    out
}

fn assert_saved_byte(sb: &Sandbox, head: &str) {
    let restored = sb.0.join("recovered");
    sb.restored(head, &restored);
    assert_eq!(
        fs::read(restored.join("db.bin")).unwrap()[100],
        b'Z',
        "saved content must include the edit"
    );
}

#[test]
fn save_captures_a_mapped_edit_even_when_the_cached_stat_is_unchanged() {
    let sb = Sandbox::bare("mapped-save");
    let map = Mapped::new(&sb.project().join("db.bin"));
    ok(sb.ckpt(&["save", "--json"]));
    map.edit_without_stat_change();
    ok(sb.ckpt(&["save", "--json"]));
    assert_saved_byte(&sb, "main");
}

#[test]
fn diff_detects_a_mapped_edit_even_when_the_cached_stat_is_unchanged() {
    let sb = Sandbox::bare("mapped-diff");
    let map = Mapped::new(&sb.project().join("db.bin"));
    ok(sb.ckpt(&["save", "--json"]));
    ok(sb.ckpt(&["diff", "--json"]));
    map.edit_without_stat_change();
    let out = sb.ckpt(&["diff", "--json"]);
    assert!(
        out.code == 0 || out.code == 3,
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(
        int(&json(&out), &["summary", "files_differing"]),
        1,
        "{}",
        out.stdout
    );
}

#[test]
fn workspace_status_does_not_call_an_unsaved_mapped_edit_saved() {
    let sb = Sandbox::bare("mapped-status");
    let map = Mapped::new(&sb.project().join("db.bin"));
    ok(sb.ckpt(&["save", "--json"]));
    let initial = ok(sb.ckpt(&["ws", "status", "--json"]));
    assert_eq!(text(&json(&initial), &["saved", "state"]), "saved");
    map.edit_without_stat_change();
    let out = ok(sb.ckpt(&["ws", "status", "--json"]));
    assert_eq!(text(&json(&out), &["saved", "state"]), "unsaved");
    assert_eq!(int(&json(&out), &["saved", "modified"]), 1);
}

#[test]
fn workspace_save_captures_a_mapped_edit_despite_a_warm_cache() {
    let sb = Sandbox::new("mapped-ws-save");
    let tree = sb.tree("alpha");
    let map = Mapped::new(&tree.join("db.bin"));
    let id = sb.adopt(&tree);
    ok(sb.ckpt(&["ws", "save", "alpha", "--json"]));
    map.edit_without_stat_change();
    ok(sb.ckpt(&["ws", "save", "alpha", "--json"]));
    assert_saved_byte(&sb, &id);
}

#[test]
fn reclaim_rescue_contains_a_mapped_edit_made_before_the_command() {
    let sb = Sandbox::new("mapped-reclaim-rescue");
    let tree = sb.tree("alpha");
    let map = Mapped::new(&tree.join("db.bin"));
    let id = sb.adopt(&tree);
    ok(sb.ckpt(&["ws", "save", "alpha", "--json"]));
    map.edit_without_stat_change();
    ok(sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]));
    assert!(!tree.exists());
    assert_saved_byte(&sb, &id);
}

#[test]
fn restore_rescue_contains_a_mapped_edit_despite_a_warm_cache() {
    let sb = Sandbox::bare("mapped-restore-rescue");
    let map = Mapped::new(&sb.project().join("db.bin"));
    ok(sb.ckpt(&["save", "--json"]));
    map.edit_without_stat_change();
    let out = ok(sb.ckpt(&[
        "restore-files",
        "main",
        "--yes",
        "--confirm-unusual",
        "--json",
    ]));
    let doc = json(&out);
    assert_saved_byte(&sb, text(&doc, &["rescue_head"]));
}
