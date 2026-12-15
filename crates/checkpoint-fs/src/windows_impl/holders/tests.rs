//! What the public answers cannot show: the tree changing at a chosen moment
//! of the scan, the buffers, the snapshot, and how a pid gets its name. The
//! holder kinds are in `tests/windows_holders.rs`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::super::process;
use super::ask::{is_stream_name, parse_process_ids, process_ids, users_of, vouched, Use};
use super::processes::now;
use super::*;
use crate::backend::DirHandle;

#[path = "../../../tests/support/holder.rs"]
mod holder;
use holder::{Hold, Holder as Child, GENERIC_READ};

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

const ALL: u32 = 7;
/// Long enough for a virus scanner to pass through.
const PATIENT: Duration = Duration::from_secs(60);

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let path = std::env::temp_dir().join(format!("ckpt-holders-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    fn file(&self, rel: &str) -> PathBuf {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"bytes").unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .access_mode(0x80) // FILE_READ_ATTRIBUTES
        .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
        .open(path)
        .unwrap()
}

/// Scan with one thread, so directories are listed in a known order, calling
/// `step` with the number of the listing (from 0) and the directory.
fn scan_with(tree: &Path, retry: Duration, step: impl Fn(usize, &str) + Send + Sync) -> Outcome {
    let listed = Mutex::new(0usize);
    let hook = |place: &[OsString]| {
        let number = {
            let mut listed = listed.lock().unwrap();
            *listed += 1;
            *listed - 1
        };
        step(number, &walk::shown(place));
    };
    let options = HolderOptions { workers: 1, retry };
    let root = WinDir::open_root(tree).unwrap();
    scan(&root, Look::Everything, options, &hook)
}

fn assert_seen(outcome: Outcome, pid: u32, path: &str) {
    let Outcome::Seen(held) = outcome else {
        panic!("{pid} holds {path}");
    };
    let row = held.processes.iter().find(|row| row.pid == pid);
    assert_eq!(row.map(|row| row.path.as_str()), Some(path), "{held:?}");
}

#[test]
fn an_entry_that_vanishes_before_it_is_asked_needs_no_answer() {
    let scratch = Scratch::new("vanish");
    let file = scratch.file("gone.txt");
    let inner = scratch.file("folder/inner.txt");
    scratch.file("stays.txt");
    let outcome = scan_with(&scratch.0, Duration::ZERO, |number, _| {
        if number == 0 {
            std::fs::remove_file(&file).unwrap();
            std::fs::remove_file(&inner).unwrap();
            std::fs::remove_dir(inner.parent().unwrap()).unwrap();
        }
    });
    // Without a second look, which would not meet the entry at all.
    match outcome {
        Outcome::Nothing => {}
        // A virus scanner passing through.
        Outcome::Seen(held) => assert_eq!(held.unanswered.entries, 0, "{held:?}"),
        Outcome::CannotTell(why) => panic!("{why:?}"),
    }
}

/// An entry made after its folder was listed is found by the next listing.
#[test]
fn an_entry_that_appears_during_the_scan_is_asked() {
    let scratch = Scratch::new("appear");
    scratch.file("first.txt");
    let late = scratch.0.join("late").join("new.txt");
    let child = Mutex::new(None);
    let outcome = scan_with(&scratch.0, PATIENT, |number, _| {
        if number == 0 {
            std::fs::create_dir(late.parent().unwrap()).unwrap();
            std::fs::write(&late, b"new").unwrap();
            let holder = Child::new(Hold::Open(GENERIC_READ, ALL), &late);
            *child.lock().unwrap() = Some(holder);
        }
    });
    let child = child.into_inner().unwrap().unwrap();
    assert_seen(outcome, child.pid, "late/new.txt");
}

/// A held file that moves from a folder not listed yet to one that was is in
/// neither listing of the first pass.
#[test]
fn a_held_entry_that_moves_behind_the_scan_is_asked() {
    let scratch = Scratch::new("move");
    let from = scratch.file("a/held.txt");
    let to = scratch.0.join("b").join("held.txt");
    std::fs::create_dir(to.parent().unwrap()).unwrap();
    let child = Child::new(Hold::Open(GENERIC_READ, ALL), &from);
    let order = Mutex::new(Vec::new());
    let outcome = scan_with(&scratch.0, PATIENT, |_, place| {
        let mut order = order.lock().unwrap();
        order.push(place.to_string());
        if order.len() == 2 {
            std::fs::rename(&from, &to).unwrap();
        }
    });
    let order = order.into_inner().unwrap();
    assert_eq!(order[..3], [".", "b", "a"], "the move went behind the scan");
    assert_seen(outcome, child.pid, "b/held.txt");
}

/// A process seen, and gone before it was named: the entry is asked again and
/// is free.
#[test]
fn a_holder_that_exits_during_the_scan_does_not_hold_the_tree() {
    let scratch = Scratch::new("exit");
    let file = scratch.file("held.txt");
    let child = Mutex::new(Some(Child::new(Hold::Open(GENERIC_READ, ALL), &file)));
    let outcome = scan_with(&scratch.0, PATIENT, |number, _| {
        // The second listing: the first pass has asked every entry.
        if number == 1 {
            child.lock().unwrap().take().unwrap().release();
        }
    });
    assert!(child.into_inner().unwrap().is_none());
    assert!(matches!(outcome, Outcome::Nothing));
}

/// A tree that never stops changing is not free.
#[test]
fn a_tree_that_keeps_changing_cannot_be_told() {
    let scratch = Scratch::new("busy");
    scratch.file("first.txt");
    let listed = Mutex::new(0);
    let hook = |_: &[OsString]| {
        let mut listed = listed.lock().unwrap();
        *listed += 1;
        std::fs::write(scratch.0.join(format!("{listed}.txt")), b"new").unwrap();
    };
    let options = HolderOptions {
        workers: 1,
        retry: Duration::ZERO,
    };
    let root = WinDir::open_root(&scratch.0).unwrap();
    let Outcome::CannotTell(why) = scan(&root, Look::Everything, options, &hook) else {
        panic!("not every entry was asked");
    };
    assert_eq!(why.sample[0].0, ".");
    let why = &why.sample[0].1.message;
    assert!(why.contains("kept changing"), "{why}");
}

/// The answer grows past every buffer, whatever the first one was.
#[test]
fn a_list_of_processes_longer_than_the_buffer_is_read_whole() {
    let scratch = Scratch::new("buffer");
    let path = scratch.file("shared.txt");
    let hold = Hold::Open(GENERIC_READ, ALL);
    let children: Vec<Child> = (0..5).map(|_| Child::new(hold, &path)).collect();
    let file = open(&path);
    // Nothing, less than the count, the count alone, room for one, for four,
    // for exactly five, and for more.
    for room in [0, 4, 8, 16, 40, 48, 4096] {
        let pids = process_ids(&file, room).unwrap();
        for child in &children {
            assert!(pids.contains(&child.pid), "{room}: {pids:?}");
        }
        // The handle asked through is not in its own answer.
        assert!(!pids.contains(&std::process::id()), "{room}: {pids:?}");
    }
}

/// The walk holds each directory it asks, so each answer must show that the
/// system sees this process there.
#[test]
fn an_answer_that_leaves_this_process_out_is_no_answer() {
    let scratch = Scratch::new("vouched");
    let file = open(&scratch.0);
    assert!(vouched(users_of(&file)).failed.is_some());
    let _held = open(&scratch.0);
    let users = vouched(users_of(&file));
    assert!(users.own && users.failed.is_none(), "{users:?}");
}

#[test]
fn a_malformed_list_of_processes_is_no_answer() {
    let list = |count: u32, ids: &[u64]| {
        let mut bytes = u64::from(count).to_le_bytes().to_vec();
        ids.iter().for_each(|id| bytes.extend(id.to_le_bytes()));
        bytes
    };
    assert_eq!(parse_process_ids(&list(0, &[])), Some(vec![]));
    assert_eq!(parse_process_ids(&list(2, &[4, 1234])), Some(vec![4, 1234]));
    for malformed in [
        Vec::new(),
        list(2, &[4]),
        list(u32::MAX, &[4]),
        // Not a pid.
        list(1, &[1 << 32]),
    ] {
        assert_eq!(parse_process_ids(&malformed), None, "{malformed:?}");
    }
}

#[test]
fn only_a_streams_name_opens_a_stream() {
    let name = |text: &str| is_stream_name(&text.encode_utf16().collect::<Vec<_>>());
    assert!(name(":side:$DATA"));
    assert!(name(":Zone.Identifier:$DATA"));
    for other in [
        "",
        ":",
        "::",
        "::$DATA",
        "side",
        "side:$DATA",
        ":side",
        ":a:b:c",
        ":..\\x:$DATA",
        ":a/b:$DATA",
        ":a\0:$DATA",
        "\\a:b:$DATA",
    ] {
        assert!(!name(other), "{other:?}");
    }
}

/// Protected and other accounts' processes are there by name, and this one
/// with all that is known about it.
#[test]
fn the_snapshot_names_every_process() {
    let running = processes::snapshot().unwrap();
    assert_eq!(running[&4].name.as_deref(), Some("System"));
    assert!(running
        .iter()
        .all(|(pid, process)| *pid == 0 || process.name.is_some()));
    let me = &running[&std::process::id()];
    let exe = std::env::current_exe().unwrap();
    assert_eq!(me.name.as_deref(), exe.file_name().unwrap().to_str());
    assert_eq!(me.account, Some(owner::current_user().unwrap()));
    assert!(me.created > 0 && me.created <= now());
    let process::ProcessProbe::Present(Some(created)) = process::process_probe(std::process::id())
    else {
        panic!("this process runs");
    };
    assert_eq!(me.created.to_string(), created);
}

#[test]
fn a_malformed_snapshot_is_refused() {
    use std::mem::offset_of;
    use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION as Row;
    const BASE: usize = 0x10_0000;
    let row = |next: u32, name_at: usize, len: u16| {
        let mut bytes = vec![0u8; size_of::<Row>()];
        let mut put = |at: usize, value: &[u8]| bytes[at..at + value.len()].copy_from_slice(value);
        put(0, &next.to_le_bytes());
        let name = offset_of!(Row, ImageName);
        put(name, &len.to_le_bytes());
        put(name + 8, &name_at.to_le_bytes());
        put(offset_of!(Row, UniqueProcessId), &1234usize.to_le_bytes());
        put(offset_of!(Row, SessionId), &7u32.to_le_bytes());
        bytes.extend("x.exe".encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    };
    let end = size_of::<Row>();
    let parsed = processes::parse(&row(0, BASE + end, 10), BASE).unwrap();
    assert_eq!(parsed[&1234].name.as_deref(), Some("x.exe"));
    assert_eq!(parsed[&1234].session, 7);
    for malformed in [
        // A name past the end, before the start, and a record past the end.
        row(0, BASE + end, 12),
        row(0, BASE - 2, 10),
        row(u32::MAX, BASE + end, 10),
        row(end as u32, BASE + end, 10),
    ] {
        assert_eq!(processes::parse(&malformed, BASE), None);
    }
}

const ME: &str = "S-1-5-21-1-2-3-1001";

fn running(name: &str, created: i64, account: Option<&str>) -> Process {
    Process {
        name: Some(name.to_string()),
        session: 1,
        created,
        account: account.map(str::to_string),
    }
}

/// The scan's rule for who a pid is: never a process younger than the answer
/// it was in, and never dropped for want of a name.
#[test]
fn a_pid_given_to_a_new_process_is_kept_without_its_name() {
    let answered_at = 1_000_000_000;
    let found = [Found::for_test(
        &["a.txt"],
        (1..=6)
            .map(|pid| Use {
                pid,
                stream: None,
                answered_at,
            })
            .collect(),
    )];
    let rows = |now: &[(u32, Process)]| {
        let now: HashMap<u32, Process> = now.iter().cloned().collect();
        attribute(&found, &now, Some(ME))
    };
    let others = [
        // 1 exited. 2 is a later process, 3 one too close to say.
        (2, running("later.exe", answered_at + 1, Some(ME))),
        (3, running("close.exe", answered_at - 10, Some(ME))),
        (4, running("MsMpEng.exe", 5, Some("S-1-5-18"))),
        (5, running("unknown.exe", 5, None)),
    ];
    let (holders, settled) = rows(&others);
    assert!(!settled, "nothing here is certainly this user's");
    let names: Vec<_> = holders.iter().map(|row| row.command.as_deref()).collect();
    let (defender, unknown) = (Some("MsMpEng.exe"), Some("unknown.exe"));
    let close = Some("close.exe");
    assert_eq!(names, [None, None, close, defender, unknown, None]);
    let mine: Vec<_> = holders.iter().map(|row| row.mine).collect();
    assert_eq!(mine, [None, None, Some(true), Some(false), None, None]);

    let mut with_mine = others.to_vec();
    with_mine.push((6, running("editor.exe", 5, Some(ME))));
    let (holders, settled) = rows(&with_mine);
    assert!(settled, "this user's process is reported at once");
    assert_eq!(holders.len(), 6, "with everyone else who was seen");
    assert_eq!(holders[5].mine, Some(true));
}
