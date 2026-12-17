//! The newest last write beneath some folders of a tree (Windows parity PR 9):
//! a build tool takes a source file for unchanged when its time is not later
//! than the output's, so a recycle gives the files it places a later one than
//! anything in the build output it keeps (H154).
//!
//! Every entry is asked through a handle of its own, for attributes only. The
//! time in a folder's listing is not used: it is brought up to date when a
//! handle that used that very name closes, and Cargo writes its output under
//! one name of a hard link and leaves the other. Links and junctions are
//! neither entered nor counted: what they lead to is not in the tree.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use checkpoint_format::CheckpointError;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES,
};

use super::changes::system_time;
use super::pool::{drain, lock};
use super::survey::Sampled;
use super::{file_information, nt_open_reparse, Reparse, WinDir, FILE_OPEN};
use crate::backend::DirHandle;

/// What [`newest_write`] found.
#[derive(Debug, Default)]
pub struct NewestWrite {
    /// The newest last write of any file or folder, and which has it.
    pub newest: Option<(SystemTime, String)>,
    /// What could not be looked at: it may be newer.
    pub unread: Sampled<CheckpointError>,
}

enum Job {
    Start,
    Entry(Arc<Node>, OsString),
}

struct Node {
    dir: WinDir,
    /// Relative to the tree, `/`-separated; empty for its top.
    path: String,
}

/// Ask every entry of the folders `roots` of the tree `top`, which are named
/// relative to it with `/`, themselves included. One that is not there has no
/// time.
pub(crate) fn newest_write(top: &WinDir, roots: &[String], workers: usize) -> NewestWrite {
    let found = Mutex::new(NewestWrite::default());
    drain(workers.clamp(1, 64), Job::Start, &|job| match job {
        Job::Start => roots
            .iter()
            .filter_map(|root| match parent_of(top, root) {
                Ok(found) => found,
                Err(e) => {
                    unread(&found, root, e);
                    None
                }
            })
            .collect(),
        Job::Entry(parent, name) => entry(&found, &parent, &name),
    });
    found.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// The folder that holds `root`, opened name by name from the held top.
fn parent_of(top: &WinDir, root: &str) -> io::Result<Option<Job>> {
    let (above, name) = root.rsplit_once('/').unwrap_or(("", root));
    let mut dir = top.try_clone()?;
    for part in above.split('/').filter(|part| !part.is_empty()) {
        dir = match dir.open_subdir_read(OsStr::new(part)) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
    }
    let path = above.to_string();
    Ok(Some(Job::Entry(Arc::new(Node { dir, path }), name.into())))
}

fn unread(found: &Mutex<NewestWrite>, path: &str, error: io::Error) {
    let error = crate::error::io(error, "look at when the entry was written", path);
    lock(found).unread.add(path, error);
}

fn entry(found: &Mutex<NewestWrite>, parent: &Node, name: &OsStr) -> Vec<Job> {
    let shown = name.to_string_lossy();
    let path = match parent.path.as_str() {
        "" => shown.into_owned(),
        above => format!("{above}/{shown}"),
    };
    match look(found, &parent.dir, name, &path) {
        Ok(None) => Vec::new(),
        Ok(Some((dir, names))) => {
            let node = Arc::new(Node { dir, path });
            let entry = |name| Job::Entry(node.clone(), name);
            names.into_iter().map(entry).collect()
        }
        // Gone since the listing: it is no output any more.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            unread(found, &path, e);
            Vec::new()
        }
    }
}

/// Note the entry's time; a folder's own entries come back.
fn look(
    found: &Mutex<NewestWrite>,
    dir: &WinDir,
    name: &OsStr,
    path: &str,
) -> io::Result<Option<(WinDir, Vec<OsString>)>> {
    let file = nt_open_reparse(
        dir.raw(),
        name,
        FILE_READ_ATTRIBUTES,
        FILE_OPEN,
        0,
        Reparse::OpenTheLink,
    )?;
    let info = file_information(file.as_raw_handle() as HANDLE)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(None);
    }
    let written = info.ftLastWriteTime;
    let ticks = (u64::from(written.dwHighDateTime) << 32) | u64::from(written.dwLowDateTime);
    let at = system_time(i64::try_from(ticks).unwrap_or(i64::MAX));
    {
        let mut found = lock(found);
        if found.newest.as_ref().is_none_or(|(newest, _)| at > *newest) {
            found.newest = Some((at, path.to_string()));
        }
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Ok(None);
    }
    drop(file);
    let folder = dir.open_subdir_read(name)?;
    let names = folder.entries()?.into_iter().map(|e| e.name).collect();
    Ok(Some((folder, names)))
}
