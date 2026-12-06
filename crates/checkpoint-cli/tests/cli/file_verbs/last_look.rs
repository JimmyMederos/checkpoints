//! The last look before a restore deletes or replaces a file (docs/HAZARDS.md
//! S2-1, S2-2; PR #4 review 2). Real binary, both OSes where the mechanism
//! exists on both.
//!
//! S2-1: a write that moves neither the modification time nor the change time
//! (a store into a page of a memory mapping that is already dirty) used to be
//! invisible to the stamp the restore compared. The restore now compares the
//! file's CONTENT with what its rescue holds, immediately before it deletes
//! or replaces it.
//!
//! S2-2: between the last look and the unlink or the replacing rename a file
//! could be edited by name and the edit was lost. The restore now moves the
//! file aside first (a rename that replaces nothing), looks at it there, and
//! only then deletes it; the name is vacant meanwhile, so a program that
//! writes the name creates a new file, which nothing touches.

use super::resolve::{
    code_of, edit_all, edited, files, project, rescue_contents, rescues_made_since, saved,
    some_rescue_holds, write, LOAD_YES,
};
use super::support::{json, run, run_paused};

/// The seam inside the last look: the file has been moved aside and found to
/// be exactly what the rescue holds; nothing has been removed.
const VERIFIED: &str = "restore:verified-before-removal";

/// A shared, writable memory mapping of a file, held by the TEST PROCESS while
/// the restore runs in another: "a program that keeps a database open".
#[cfg(target_os = "linux")]
mod mapped {
    use std::os::fd::AsRawFd;

    extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
        fn munmap(addr: *mut u8, len: usize) -> i32;
    }

    const PROT_READ_WRITE: i32 = 0x1 | 0x2;
    const MAP_SHARED: i32 = 0x1;

    pub struct Mapped {
        ptr: *mut u8,
        len: usize,
        _file: std::fs::File,
    }

    impl Mapped {
        pub fn open(path: &std::path::Path) -> Mapped {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            let len = file.metadata().unwrap().len() as usize;
            // Safety: a fresh shared mapping of an open file of `len` bytes;
            // the pointer is only used through `write`, bounds-checked, and
            // unmapped on drop.
            let ptr = unsafe {
                mmap(
                    std::ptr::null_mut(),
                    len,
                    PROT_READ_WRITE,
                    MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(ptr as isize, -1, "mmap failed");
            Mapped {
                ptr,
                len,
                _file: file,
            }
        }

        /// Store `bytes` at `at` through the mapping. No system call: when the
        /// page is already dirty, no timestamp moves.
        pub fn write(&self, at: usize, bytes: &[u8]) {
            assert!(at + bytes.len() <= self.len);
            // Safety: the range is inside the mapping, which is live.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(at), bytes.len()) };
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            // Safety: unmapping exactly what `open` mapped.
            unsafe { munmap(self.ptr, self.len) };
        }
    }
}

/// THE REVIEWER'S REPRO (S2-1, `linux_mmap.sh`). A program has a file mapped.
/// Its first store dirties the page (the times move, once). More than the
/// racy margin later, the restore rescues the tree; then the program stores
/// again into the still-dirty page, which moves neither time. The restore
/// must not overwrite that store: it is in no rescue.
/// (Fails before the fix: the stamp said "unchanged", the file was replaced
/// and the second store was gone.)
#[cfg(target_os = "linux")]
#[test]
fn a_write_through_a_memory_mapping_after_the_rescue_is_not_overwritten() {
    let temp = project("l-mmap");
    edit_all(&temp);
    let victim = temp.0.join("work/b.txt");
    let map = mapped::Mapped::open(&victim);
    map.write(0, b"FIRST!");
    // Older than the 2 s margin inside which the old design hashed the file.
    std::thread::sleep(std::time::Duration::from_millis(2600));

    let out = run_paused(
        &temp.0,
        "materialize:before-file-publish",
        &LOAD_YES,
        || {
            map.write(7, b"SECOND");
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("b.txt"), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("This path was not deleted or overwritten"),
        "{}",
        out.stderr
    );
    let now = std::fs::read_to_string(&victim).unwrap();
    assert!(
        now.contains("SECOND"),
        "the second store was overwritten: {now:?}"
    );

    // Finishing takes a new rescue, which holds that store.
    drop(map);
    let again = run(
        &temp.0,
        &["load", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        rescues
            .iter()
            .any(|r| r.get("b.txt").is_some_and(|t| t.contains("SECOND"))),
        "no rescue holds the second store: {rescues:?}"
    );
}

/// R18(1): the refusal describes the path it protected, even when an earlier
/// replacement has already landed. Exercise both public error renderings and
/// read back the exact rescue named in the durable interrupted-restore record.
fn partial_restore_refusal(json_output: bool) {
    let temp = project(if json_output {
        "partial-json"
    } else {
        "partial-text"
    });
    edit_all(&temp);
    let before = edited();
    let mut args = LOAD_YES.to_vec();
    if json_output {
        args.push("--json");
    }
    let out = run_paused(&temp.0, "materialize:before-file-publish", &args, || {
        // An armed seam makes the executor's file pool sequential. This is
        // before a.txt's replacement and b.txt's last look, on both OSes.
        let now = files(&temp);
        assert_eq!(now["a.txt"], before["a.txt"]);
        assert_eq!(now["b.txt"], before["b.txt"]);
        write(&temp, "b.txt", "LATE EDIT AFTER THE RESCUE\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let now = files(&temp);
    assert_eq!(now["a.txt"], saved()["a.txt"], "{now:?}");
    assert_eq!(now["b.txt"], "LATE EDIT AFTER THE RESCUE\n", "{now:?}");
    assert_eq!(now["c.txt"], before["c.txt"], "{now:?}");

    let record_path = temp.0.join(".checkpoints/restore/restore-intent.json");
    let record =
        checkpoint_format::parse_json(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    let record = record.as_object().unwrap();
    assert_eq!(
        record.get("phase").and_then(|v| v.as_str()),
        Some("writing")
    );
    let head = record.get("rescue_head").and_then(|v| v.as_str()).unwrap();
    let rescue_ref = record.get("rescue_ref").and_then(|v| v.as_str()).unwrap();

    let message = if json_output {
        let doc = json(&out);
        let doc = doc.as_object().unwrap();
        assert_eq!(
            doc.get("code").and_then(|v| v.as_str()),
            Some("restore/changed-after-rescue")
        );
        let details = doc.get("details").unwrap().as_object().unwrap();
        assert_eq!(details.get("path").and_then(|v| v.as_str()), Some("b.txt"));
        assert_eq!(
            details.get("rescue_head").and_then(|v| v.as_str()),
            Some(head)
        );
        assert_eq!(
            details.get("rescue_ref").and_then(|v| v.as_str()),
            Some(rescue_ref)
        );
        doc.get("message")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string()
    } else {
        assert_eq!(
            code_of(&out),
            "restore/changed-after-rescue",
            "{}",
            out.stderr
        );
        assert!(out.stderr.contains("b.txt"), "{}", out.stderr);
        out.stderr.clone()
    };
    assert!(
        message.contains("This path was not deleted or overwritten"),
        "{message}"
    );
    assert!(
        message.contains("Earlier paths may already have been deleted or overwritten"),
        "{message}"
    );
    assert!(
        !message.contains("Nothing was deleted or overwritten"),
        "{message}"
    );
    assert!(message.contains("its record stays"), "{message}");
    assert!(
        message.contains("`ckpt load --continue --store="),
        "{message}"
    );
    assert!(message.contains(&format!("head \"{head}\"")), "{message}");
    assert!(message.contains(rescue_ref), "{message}");

    // Abort really restores the pre-attempt tree, releasing the record so
    // the named rescue can also be materialized and compared independently.
    let abort = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(abort.code, 0, "{}{}", abort.stdout, abort.stderr);
    assert_eq!(files(&temp), before);
    let completed =
        checkpoint_format::parse_json(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(
        completed
            .as_object()
            .unwrap()
            .get("phase")
            .and_then(|v| v.as_str()),
        Some("complete")
    );
    assert_eq!(rescue_contents(&temp, head), before);
}

#[test]
fn a_partial_restore_refusal_reports_prior_changes_in_text() {
    partial_restore_refusal(false);
}

#[test]
fn a_partial_restore_refusal_reports_prior_changes_in_json() {
    partial_restore_refusal(true);
}

/// Try to write a file by name, as a program would; report whether it could.
fn try_write(temp: &super::support::TempDir, rel: &str, text: &str) -> bool {
    let path = temp.0.join("work").join(rel);
    std::fs::write(path, text).is_ok()
}

/// S2-2, delete (`linux_window.sh`). A file the restore will delete has been
/// looked at and found to be what the rescue holds; the person then writes it.
/// - Linux: the restore has the entry aside and the name is vacant, so the
///   write makes a NEW file at the name; the restore deletes the entry it
///   looked at and leaves the new file.
/// - Windows: the restore holds the file with writers denied, so the write is
///   refused by the system (a loud error, not a silent loss) and the file is
///   deleted as planned.
///
/// Either way nothing is silently lost.
#[test]
fn a_file_written_at_a_name_after_the_last_look_is_not_silently_lost() {
    let temp = project("l-delete-gap");
    edit_all(&temp);
    write(
        &temp,
        "extra.txt",
        "user extra
",
    );
    let landed = std::cell::Cell::new(false);
    let out = run_paused(&temp.0, VERIFIED, &LOAD_YES, || {
        landed.set(try_write(
            &temp,
            "extra.txt",
            "WRITTEN IN THE GAP
",
        ));
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let now = files(&temp);
    if landed.get() {
        assert_eq!(
            now.get("extra.txt").map(String::as_str),
            Some(
                "WRITTEN IN THE GAP
"
            ),
            "the file written in the gap was deleted: {now:?}"
        );
    } else {
        if !cfg!(windows) {
            panic!("a write was refused where nothing keeps writers out");
        }
        assert!(!now.contains_key("extra.txt"), "{now:?}");
    }
    for (name, text) in saved() {
        assert_eq!(now[&name], text, "{now:?}");
    }
    // The rescue holds the file as it was when it was looked at.
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        some_rescue_holds(
            &rescues,
            "extra.txt",
            "user extra
"
        ),
        "{rescues:?}"
    );
    assert_no_aside_names(&temp);
}

/// S2-2, replace. The same gap before the replacing rename. Where the write
/// lands (Linux: the name is vacant) the new file is not overwritten: the
/// restore stops, says which file, and `--continue` takes a rescue that holds
/// it. Where the system refuses the write (Windows) the replace goes ahead.
#[test]
fn a_file_written_at_a_name_after_the_last_look_is_not_replaced() {
    let temp = project("l-replace-gap");
    edit_all(&temp);
    let landed = std::cell::Cell::new(false);
    let out = run_paused(&temp.0, VERIFIED, &LOAD_YES, || {
        landed.set(try_write(
            &temp,
            "a.txt",
            "WRITTEN IN THE GAP
",
        ));
    });
    if !landed.get() {
        if !cfg!(windows) {
            panic!("a write was refused where nothing keeps writers out");
        }
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(files(&temp), saved());
        return;
    }
    // The old file was removed after it matched the rescue, so the refusal says
    // that (it used to say "nothing was deleted"): the other program's file is
    // left alone, the new content waits in the staged file, and --continue
    // finishes.
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/replaced-half-done",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("removed from disk"), "{}", out.stderr);
    assert!(
        out.stderr.contains("That other file was left alone"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("NOT touched"), "{}", out.stderr);
    assert!(
        out.stderr.contains("waiting, complete, as write-"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("`ckpt load --continue --store="),
        "{}",
        out.stderr
    );
    assert_eq!(
        files(&temp)["a.txt"],
        "WRITTEN IN THE GAP
"
    );
    assert_no_aside_names(&temp);

    let again = run(
        &temp.0,
        &["load", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        some_rescue_holds(
            &rescues,
            "a.txt",
            "WRITTEN IN THE GAP
"
        ),
        "{rescues:?}"
    );
}

/// Nothing named `ckpt-aside-*` or `ckpt-recovered-*` survives a finished or
/// refused restore in the ordinary case.
fn assert_no_aside_names(temp: &super::support::TempDir) {
    let leftovers: Vec<String> = files(temp)
        .into_keys()
        .filter(|name| name.contains("ckpt-aside-") || name.contains("ckpt-recovered-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
