//! Is anything open in a tree, asked in milliseconds (Windows parity PR 9)?
//!
//! NTFS refuses to rename a folder while ANY handle is open beneath it: any
//! access, any share mode, at any depth, a working directory, a watch and a
//! stream included. It refuses that also when the new name is the one the
//! folder has, and such a rename changes nothing: no time, no id, no short
//! name, no access list, nothing in the change journal (each measured, for an
//! administrator and for a standard user). So the rename is a question.
//!
//! What it does not see, and who does:
//! - a handle on the folder ITSELF, or a stream of it, that shares everything:
//!   the folder is asked for its users, here. One that does not share deletes,
//!   as a working directory, refuses the open below;
//! - a file mapped for writing with its handles closed, a loaded DLL and a
//!   running program: [`scan_removal_blockers`](super::scan_removal_blockers);
//! - a file mapped only to be read with its handles closed, and a program that
//!   only reads a file it opened by a hard link OUTSIDE the tree: nobody but
//!   [`scan_everything`](super::scan_everything). Neither can write, so neither
//!   can lose anything.
//!
//! So [`OpenCheck::NothingOpen`] is not [`HolderAnswer::Free`](super::HolderAnswer::Free).
//!
//! The name must be, letter for letter, the one the folder has: any other is a
//! real rename. It is read from the handle the rename acts on, and that handle
//! does not share deletes, so nobody can change the name in between.
//!
//! A program with a lease on a file beneath makes the rename wait for its
//! answer. The wait is cut off after [`LIMIT`], and the thread comes back from
//! the call before this function does: nothing is left running, and a rename
//! that got through in the last moment has done what all of them do, nothing.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant};

use checkpoint_format::CheckpointError;
use windows_sys::Wdk::Storage::FileSystem::{FILE_DIRECTORY_FILE, FILE_SYNCHRONOUS_IO_NONALERT};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
};

use super::super::handle_path::{handle_path_as, VOLUME_NAME_GUID};
use super::super::identity::handle_identity;
use super::super::replace::rename_handle;
use super::super::{nt_open, nt_open_shared, owner, Reparse, WinDir, FILE_OPEN};
use super::ask::{users_of, Users};
use super::walk::Found;
use super::{attribute, processes, Holder, FIRST_PAUSE, LONGEST_PAUSE};
use crate::backend::HandleIdentity;
use crate::wait_limit::{is_held_up, within, Limits};

/// How long the rename may wait for a program's answer to a lease.
const LIMIT: Limits = Limits {
    one: Duration::from_secs(3),
    all: Duration::from_secs(3),
};
/// ERROR_ACCESS_DENIED: what the rename answers for a handle beneath.
const DENIED: i32 = 5;
/// ERROR_SHARING_VIOLATION.
const HELD: i32 = 32;

/// Is a handle open on a folder, or on anything beneath it?
#[derive(Debug)]
#[must_use]
pub enum OpenCheck {
    /// None is. A program can use the tree without one; see the module's
    /// documentation for which, and for what finds it.
    NothingOpen,
    /// Programs have the folder itself open, or a stream of it.
    Top(Vec<Holder>),
    /// Windows refused the rename, as it does while something beneath the
    /// folder is open. It does not say what, nor by whom.
    Beneath,
    CannotTell(CheckpointError),
}

/// Ask the folder `name` of `parent`, which must be the one `expected` names. A
/// handle that is gone within `retry` is a passing one, a virus scanner's or an
/// indexer's.
pub(crate) fn anything_open(
    parent: &WinDir,
    name: &OsStr,
    expected: HandleIdentity,
    retry: Duration,
) -> OpenCheck {
    let started = Instant::now();
    let mut pause = FIRST_PAUSE;
    loop {
        let (answer, may_pass) = within(LIMIT, || ask(parent, name, expected));
        let left = retry.saturating_sub(started.elapsed());
        if !may_pass || left.is_zero() {
            return answer;
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

/// The answer, and whether it can be another one a moment later.
fn ask(parent: &WinDir, name: &OsStr, expected: HandleIdentity) -> (OpenCheck, bool) {
    let shown = name.to_string_lossy();
    let untold = |error, what| OpenCheck::CannotTell(crate::error::io(error, what, &shown));
    let cannot = |error, what| (untold(error, what), false);
    let folder = match nt_open_shared(
        parent.raw(),
        name,
        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_OPEN,
        FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        Reparse::NoFollow,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    ) {
        Ok(folder) => folder,
        // Somebody has it open and does not share deletes, or has it open to
        // delete or rename it. Who, if it is still so.
        Err(e) if e.raw_os_error() == Some(HELD) => {
            let users = nt_open(
                parent.raw(),
                name,
                FILE_READ_ATTRIBUTES,
                FILE_OPEN,
                FILE_DIRECTORY_FILE,
            )
            .map(|folder| users_of(&folder));
            return match users {
                Ok(users) if !users.uses.is_empty() => (OpenCheck::Top(named(users)), true),
                // Whoever it was has let go since.
                Ok(Users { failed: None, .. }) => {
                    (untold(e, "open the folder to see if it is in use"), true)
                }
                _ => cannot(e, "open the folder to see if it is in use"),
            };
        }
        Err(e) => return cannot(e, "open the folder to see if it is in use"),
    };
    match handle_identity(folder.as_raw_handle() as HANDLE) {
        Ok(found) if found == expected => {}
        Ok(_) => {
            let e = io::Error::other("another folder has its name now");
            return cannot(e, "see if the folder is in use");
        }
        Err(e) => return cannot(e, "see which folder it is"),
    }
    let mut users = users_of(&folder);
    let failed = users.failed.take();
    if !users.uses.is_empty() {
        return (OpenCheck::Top(named(users)), true);
    }
    if let Some(e) = failed {
        return cannot(e, "ask which processes use the folder");
    }
    match to_its_own_name(parent, &folder) {
        Ok(()) => (OpenCheck::NothingOpen, false),
        Err(e) if e.raw_os_error() == Some(DENIED) => (OpenCheck::Beneath, true),
        Err(e) if is_held_up(&e) => cannot(e, "ask if anything beneath the folder is open"),
        Err(e) => cannot(e, "rename the folder to the name it has"),
    }
}

/// The rename. Never to another name, and never over anything: without the
/// flag that replaces, a name that is another entry's is refused.
fn to_its_own_name(parent: &WinDir, folder: &File) -> io::Result<()> {
    // Every volume has a GUID name; not every one has a drive letter.
    let path = handle_path_as(folder, VOLUME_NAME_GUID)?;
    let stored = path
        .file_name()
        .ok_or_else(|| io::Error::other("a volume's top folder has no name"))?;
    rename_handle(folder, parent, stored, false)
}

/// Who they are.
fn named(users: Users) -> Vec<Holder> {
    let running = processes::snapshot().unwrap_or_default();
    let me = owner::current_user().ok();
    attribute(&[Found::top(users.uses)], &running, me.as_deref()).0
}
