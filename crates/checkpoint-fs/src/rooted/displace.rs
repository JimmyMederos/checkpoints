//! MOVING A NAME ASIDE BEFORE LOOKING AT IT.
//!
//! A destructive step that is preceded by a look ("is this still what was
//! rescued?") has a window between the look and the step: a program that
//! edits the file in that window loses the edit, because the unlink or the
//! replacing rename acts on the NAME and the name can denote something else
//! by then. This module closes the window the way a careful tool can: the
//! entry is first renamed, without replacing anything, to a private name in
//! the same directory (`ckpt-aside-<pid>-<random>.tmp`). From that moment the
//! name is vacant and the entry cannot be reached by name any more, so the
//! look is made at rest, through an open handle, at the private name:
//!
//! - the look accepts: the caller finishes (places the new entry with a
//!   no-replace rename, then [`Aside::discard`]s the old one);
//! - the look refuses, or anything after it fails: [`Aside::give_back`]
//!   renames the entry back with a no-replace rename. If the name has been
//!   taken meanwhile, the entry is kept under a `ckpt-recovered-...` name and
//!   the error says where, so nothing is ever lost to a refusal.
//!
//! What this cannot do (docs/HAZARDS.md S2-1/S2-2): a program that already
//! holds the file open for writing (a descriptor, a memory mapping) writes
//! through its handle to whatever the file has become. On Windows the handle
//! the look is made through denies writers (`open_file_for_removal` shares
//! read and delete only), so such a program makes the look fail (and the
//! restore refuse) instead of losing its write; on Linux there is no such
//! lock and the window is the time between the content check and the unlink.
//!
//! A filesystem that cannot rename without replacing (`RENAME_NOREPLACE`
//! unsupported: some network and FUSE filesystems) answers
//! [`Displaced::Unsupported`], and the callers keep their older, narrower
//! protocol there (look at the entry, check it is the same entry, act).

use std::ffi::OsStr;
use std::io;

use checkpoint_format::{CheckpointError, JsonValue};

use crate::backend::DirHandle;
use crate::error::{io as io_err, type_mismatch};

#[cfg(not(windows))]
use super::is_absent;
use super::publication::staging_name;
use super::{hold_existing, ExistingGuard, Held};

/// The outcome of [`displace`].
pub(crate) enum Displaced<'d, D: DirHandle> {
    /// Nothing was at the name (the guard was shown that and accepted).
    Nothing,
    /// Windows: the guard accepted the entry and it has been deleted through
    /// the handle it was looked at by (writers were denied for as long as the
    /// handle was held); the name is vacant.
    #[cfg_attr(not(windows), allow(dead_code))]
    Removed,
    /// The filesystem cannot rename without replacing.
    #[cfg_attr(all(windows, not(test)), allow(dead_code))]
    Unsupported,
    /// The entry is at a private name, and the guard accepted it.
    #[cfg_attr(windows, allow(dead_code))]
    Aside(Aside<'d, D>),
}

/// An entry moved to a private name, held for the step that follows.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct Aside<'d, D: DirHandle> {
    dir: &'d D,
    /// The name it had.
    name: &'d OsStr,
    /// The path the person knows it by (for messages).
    rel: &'d str,
    /// The private name it has now.
    aside: String,
    held: Held,
}

// Tests force the answer "this filesystem cannot rename without replacing"
// (no such filesystem is available to a test) for the calling thread.
#[cfg(test)]
thread_local! {
    pub(crate) static FORCE_UNSUPPORTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// The rename failed because the destination exists.
pub(crate) fn name_taken(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::AlreadyExists
}

/// The filesystem does not implement rename-without-replace.
#[cfg(not(windows))]
fn noreplace_unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        // EINVAL (flag unknown to the filesystem), ENOSYS, EOPNOTSUPP.
        matches!(e.raw_os_error(), Some(22) | Some(38) | Some(95))
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

/// Windows: no rename is needed. The entry is opened so that writers are
/// denied for as long as the handle is held, looked at, and deleted THROUGH
/// that handle (the deletion acts on the file that was looked at, whatever the
/// name denotes by then, and the name is vacant at once). A program that wants
/// to write the file in the meantime is told so by the system; one that
/// already had it open for writing makes the open fail (`fs/held-open`).
#[cfg(windows)]
pub(crate) fn displace<'d, D: DirHandle>(
    dir: &'d D,
    name: &'d OsStr,
    rel: &'d str,
    guard: ExistingGuard<'_>,
) -> Result<Displaced<'d, D>, CheckpointError> {
    #[cfg(test)]
    if FORCE_UNSUPPORTED.with(|f| f.get()) {
        return Ok(Displaced::Unsupported);
    }
    let held = hold_existing(dir, name, true, rel)?;
    if matches!(held, Held::Directory) {
        return Err(type_mismatch(rel, "file or symlink to unlink", "directory"));
    }
    guard(held.as_existing())?;
    match held {
        Held::Absent | Held::Directory => Ok(Displaced::Nothing),
        Held::File(file) => {
            dir.remove_opened_file(name, &file)
                .map_err(|e| io_err(e, "unlink", rel))?;
            // The name is vacant once the handle is closed on a Windows that
            // predates POSIX delete semantics.
            drop(file);
            Ok(Displaced::Removed)
        }
        Held::Link(_) | Held::Other => {
            dir.remove_file(name)
                .map_err(|e| io_err(e, "unlink", rel))?;
            Ok(Displaced::Removed)
        }
    }
}

/// Move `name` aside, look at it, and let `guard` judge it. See the module
/// docs. `Ok(Displaced::Aside)` only if the guard accepted; on a refusal the
/// entry is back under its own name (or, if that is taken, under a recovery
/// name the returned error names).
#[cfg(not(windows))]
pub(crate) fn displace<'d, D: DirHandle>(
    dir: &'d D,
    name: &'d OsStr,
    rel: &'d str,
    guard: ExistingGuard<'_>,
) -> Result<Displaced<'d, D>, CheckpointError> {
    #[cfg(test)]
    if FORCE_UNSUPPORTED.with(|f| f.get()) {
        return Ok(Displaced::Unsupported);
    }
    let aside = staging_name("ckpt-aside")?;
    match dir.rename_noreplace(name, dir, OsStr::new(&aside)) {
        Ok(()) => {}
        Err(e) if is_absent(&e) => {
            guard(super::Existing::Absent)?;
            return Ok(Displaced::Nothing);
        }
        Err(e) if noreplace_unsupported(&e) => return Ok(Displaced::Unsupported),
        Err(e) => return Err(io_err(e, "move aside before replacing", rel)),
    }
    let mut moved = Aside {
        dir,
        name,
        rel,
        aside,
        held: Held::Absent,
    };
    moved.held = match hold_existing(dir, OsStr::new(&moved.aside), true, rel) {
        Ok(Held::Absent) => {
            // Our private name vanished under us: somebody is working in
            // this directory against us. Nothing is known about the entry.
            return Err(moved.give_back(checkpoint_format::error::refusal(
                "fs/aside-lost",
                format!("{rel:?} was moved aside and then could not be found; nothing was removed"),
                checkpoint_format::JsonObject::from([("path", JsonValue::from(rel))]),
            )));
        }
        Ok(held) => held,
        Err(e) => return Err(moved.give_back(e)),
    };
    if matches!(moved.held, Held::Directory) {
        return Err(moved.give_back(type_mismatch(rel, "file or symlink to unlink", "directory")));
    }
    if let Err(refused) = guard(moved.held.as_existing()) {
        return Err(moved.give_back(refused));
    }
    Ok(Displaced::Aside(moved))
}

/// The path of a sibling of `rel`, for messages.
fn sibling_rel(rel: &str, sibling: &str) -> String {
    match rel.rfind('/') {
        Some(at) => format!("{}/{sibling}", &rel[..at]),
        None => sibling.to_string(),
    }
}

impl<D: DirHandle> Aside<'_, D> {
    /// Put the entry back, attach where it is to `error`, and return `error`.
    /// The handle is closed first (a held handle would keep the entry from
    /// being renamed on some platforms).
    pub(crate) fn give_back(self, mut error: CheckpointError) -> CheckpointError {
        let Aside {
            dir,
            name,
            rel,
            aside,
            held,
        } = self;
        drop(held);
        let aside_name = OsStr::new(&aside);
        let kept_as = match dir.rename_noreplace(aside_name, dir, name) {
            Ok(()) => return error,
            Err(_) => {
                // The name was taken (or cannot be written to). Keep the
                // entry under a name that says what it is.
                let mut original = name.to_string_lossy().into_owned();
                original.truncate(
                    original
                        .char_indices()
                        .nth(80)
                        .map_or(original.len(), |(i, _)| i),
                );
                let recovered = staging_name("ckpt-recovered")
                    .map(|n| format!("{}-{original}", n.trim_end_matches(".tmp")))
                    .unwrap_or_else(|_| format!("ckpt-recovered-{original}"));
                match dir.rename_noreplace(aside_name, dir, OsStr::new(&recovered)) {
                    Ok(()) => recovered,
                    Err(_) => aside.clone(),
                }
            }
        };
        let kept_rel = sibling_rel(rel, &kept_as);
        error.message.push_str(&format!(
            " The file could not be put back under its own name ({rel}), which has been \
             taken since; it is kept, whole, as {kept_rel}"
        ));
        error
            .detail
            .set("kept_as", JsonValue::from(kept_rel.as_str()));
        error
    }

    /// The step succeeded: remove the moved-aside entry (through the handle it
    /// was looked at by, where the platform can).
    pub(crate) fn discard(self) -> Result<(), CheckpointError> {
        let Aside {
            dir,
            aside,
            held,
            rel,
            ..
        } = self;
        let removed = match &held {
            Held::File(file) => dir.remove_opened_file(OsStr::new(&aside), file),
            _ => dir.remove_file(OsStr::new(&aside)),
        };
        drop(held);
        removed.map_err(|e| {
            io_err(
                e,
                "remove the moved-aside file (it is whole and can be deleted by hand)",
                &sibling_rel(rel, &aside),
            )
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Only the errors a filesystem answers when it does not know the flag mean
    /// "use the older protocol"; a permission or a missing name must not.
    #[test]
    fn only_an_unknown_flag_means_the_filesystem_cannot_rename_without_replacing() {
        for unsupported in [22, 38, 95] {
            assert!(noreplace_unsupported(&io::Error::from_raw_os_error(
                unsupported
            )));
        }
        for other in [1, 2, 13, 17, 18, 20, 21, 30] {
            assert!(
                !noreplace_unsupported(&io::Error::from_raw_os_error(other)),
                "errno {other}"
            );
        }
    }
}
