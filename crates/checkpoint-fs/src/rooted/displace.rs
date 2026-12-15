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

use crate::backend::{DirHandle, Unlinked};
use crate::error::{io as io_err, type_mismatch};
use crate::wait_limit::with_reserve;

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
    Removed(Unlinked),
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
    /// How the moved-aside entry is unlinked by [`Aside::discard`].
    how: Unlink,
}

/// How a removal unlinks: the restore verbs' plain unlink, or a workspace
/// removal's (read-only entries too, writers kept out, reparse points that
/// are not links refused: [`DirHandle::remove_file_for_workspace`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unlink {
    Plain,
    Workspace,
}

/// Unlink `name` of `dir` by name, as `how` says.
pub(crate) fn unlink_named<D: DirHandle>(
    dir: &D,
    name: &OsStr,
    how: Unlink,
) -> io::Result<Unlinked> {
    match how {
        Unlink::Plain => dir.remove_file(name).map(|()| Unlinked::default()),
        Unlink::Workspace => dir.remove_file_for_workspace(name),
    }
}

/// Unlink the entry `opened` (from `open_file_for_removal` or
/// `open_entry_for_removal` for `name`), as `how` says.
pub(crate) fn unlink_opened<D: DirHandle>(
    dir: &D,
    name: &OsStr,
    opened: &std::fs::File,
    how: Unlink,
) -> io::Result<Unlinked> {
    match how {
        Unlink::Plain => dir
            .remove_opened_file(name, opened)
            .map(|()| Unlinked::default()),
        Unlink::Workspace => dir.remove_opened_file_for_workspace(name, opened),
    }
}

// Tests force the answer "this filesystem cannot rename without replacing"
// (no such filesystem is available to a test) for the calling thread.
#[cfg(test)]
thread_local! {
    pub(crate) static FORCE_UNSUPPORTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

// Tests play the program that arrives in the gap between the old entry being
// vacated and the new one being placed (no real program can be made to arrive
// at that instant): a real operation on the real filesystem, run at that point
// for the calling thread.
#[cfg(test)]
thread_local! {
    pub(crate) static IN_THE_GAP: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Called after the old entry was vacated and before the new one is placed.
pub(crate) fn in_the_gap() {
    #[cfg(test)]
    IN_THE_GAP.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
}

/// The rename failed because the destination exists.
pub(crate) fn name_taken(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::AlreadyExists
}

/// The filesystem does not implement rename-without-replace.
///
/// Linux: EINVAL (flag unknown to the filesystem), ENOSYS, EOPNOTSUPP.
/// Everywhere else: never. On macOS the backend is admitted on APFS, which
/// implements `RENAME_EXCL`; a filesystem that does not is refused with the
/// error itself rather than taking the in-place path.
#[cfg(not(windows))]
fn noreplace_unsupported(e: &io::Error) -> bool {
    #[cfg(target_os = "linux")]
    {
        use rustix::io::Errno;
        [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP]
            .iter()
            .any(|errno| e.raw_os_error() == Some(errno.raw_os_error()))
    }
    #[cfg(not(target_os = "linux"))]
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
pub(crate) fn displace<'d, D: DirHandle>(
    dir: &'d D,
    name: &'d OsStr,
    rel: &'d str,
    guard: ExistingGuard<'_>,
) -> Result<Displaced<'d, D>, CheckpointError> {
    displace_as(dir, name, rel, guard, Unlink::Plain)
}

#[cfg(windows)]
pub(crate) fn displace_as<'d, D: DirHandle>(
    dir: &'d D,
    name: &'d OsStr,
    rel: &'d str,
    guard: ExistingGuard<'_>,
    how: Unlink,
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
            let unlinked =
                unlink_opened(dir, name, &file, how).map_err(|e| io_err(e, "unlink", rel))?;
            // The name is vacant once the handle is closed on a Windows that
            // predates POSIX delete semantics.
            drop(file);
            Ok(Displaced::Removed(unlinked))
        }
        // A link (or a special file) is removed through the handle it was
        // judged by: the entry itself, never its target, and never whatever
        // the name denotes by now (a name swapped for another file since the
        // look is not what is deleted).
        Held::Link(_, Some(handle)) | Held::Other(Some(handle)) => {
            let unlinked =
                unlink_opened(dir, name, &handle, how).map_err(|e| io_err(e, "unlink", rel))?;
            drop(handle);
            Ok(Displaced::Removed(unlinked))
        }
        Held::Link(_, None) | Held::Other(None) => {
            let unlinked = unlink_named(dir, name, how).map_err(|e| io_err(e, "unlink", rel))?;
            Ok(Displaced::Removed(unlinked))
        }
    }
}

/// Move `name` aside, look at it, and let `guard` judge it. See the module
/// docs. `Ok(Displaced::Aside)` only if the guard accepted; on a refusal the
/// entry is back under its own name (or, if that is taken, under a recovery
/// name the returned error names).
#[cfg(not(windows))]
pub(crate) fn displace_as<'d, D: DirHandle>(
    dir: &'d D,
    name: &'d OsStr,
    rel: &'d str,
    guard: ExistingGuard<'_>,
    how: Unlink,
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
        how,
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
pub(crate) fn sibling_rel(rel: &str, sibling: &str) -> String {
    match rel.rfind('/') {
        Some(at) => format!("{}/{sibling}", &rel[..at]),
        None => sibling.to_string(),
    }
}

/// Add one sentence to an error's message (after a full stop if it has none).
fn append_sentence(error: &mut CheckpointError, sentence: &str) {
    let said = error.message.trim_end();
    let stop = if said.ends_with(['.', '!', '?', ')']) {
        ""
    } else {
        "."
    };
    error.message = format!("{said}{stop} {sentence}");
}

/// The code of the error for a replacement that removed the old entry and then
/// did not put the new one at its name.
pub(crate) const REPLACED_HALF_DONE: &str = "fs/replaced-half-done";

/// What the entry that stood at the name has become, for the step that puts
/// the new entry there.
pub(crate) enum Vacated<'d, D: DirHandle> {
    /// Nothing stood there: no old entry was removed.
    Nothing,
    /// Windows: the old entry was deleted through its handle already.
    Removed,
    /// Linux: the old entry is at a private name, to be removed once the new
    /// one is in place or given back if it is not.
    Aside(Aside<'d, D>),
}

impl<'d, D: DirHandle> Displaced<'d, D> {
    /// `None` for a filesystem that cannot move a name aside: the caller keeps
    /// its older protocol.
    pub(crate) fn vacated(self) -> Option<Vacated<'d, D>> {
        match self {
            Displaced::Nothing => Some(Vacated::Nothing),
            Displaced::Removed(_) => Some(Vacated::Removed),
            Displaced::Aside(aside) => Some(Vacated::Aside(aside)),
            Displaced::Unsupported => None,
        }
    }
}

/// What is waiting to be put at the name, for the message of a replacement
/// that stopped half way.
pub(crate) enum Waiting {
    /// New content staged in a file beside the name (its path).
    Staged(String),
    /// A link to create, with its target.
    Link(String),
}

/// What the step that places the new entry is, for its messages.
pub(crate) struct Placement<'a> {
    pub(crate) rel: &'a str,
    /// The operation, as an error names it ("rename", "create symlink").
    pub(crate) what: &'static str,
    pub(crate) waiting: Waiting,
}

/// The step that puts the new entry at the vacated name has run (`placed`).
/// Settle the old entry accordingly, and say exactly what is where.
///
/// - placed: the old entry (if moved aside) is removed;
/// - failed for any reason but the name being taken: an entry moved aside is
///   given back; one already deleted (Windows) cannot be, and the error says
///   so ([`REPLACED_HALF_DONE`]);
/// - the name was taken in the gap: the other program file is its own and is
///   never overwritten. It is looked at and the guard asked what it is; the old
///   entry was accepted by that same guard before, so it goes (or, if it
///   cannot be removed, the error names where it is). Whatever the old entry
///   fate, the error says it.
pub(crate) fn settle<D: DirHandle>(
    dir: &D,
    name: &OsStr,
    old: Vacated<'_, D>,
    placed: io::Result<()>,
    guard: ExistingGuard<'_>,
    place: &Placement<'_>,
) -> Result<(), CheckpointError> {
    let rel = place.rel;
    let e = match placed {
        Ok(()) => {
            return match old {
                Vacated::Aside(aside) => aside.discard(),
                Vacated::Nothing | Vacated::Removed => Ok(()),
            }
        }
        Err(e) => e,
    };
    if !name_taken(&e) {
        let os_error = e.to_string();
        let error = io_err(e, place.what, rel);
        return Err(match old {
            Vacated::Aside(aside) => aside.give_back(error),
            Vacated::Removed => half_done(place, "failed", None, Some(os_error.as_str())),
            Vacated::Nothing => error,
        });
    }
    // Somebody put an entry at the vacant name between the look and the
    // placing. It is theirs and nothing rescued it: leave it, and let the guard
    // say what it is.
    let removed = match old {
        Vacated::Nothing => None,
        Vacated::Removed => Some(Ok(())),
        Vacated::Aside(aside) => {
            let at = aside.aside_rel();
            Some(aside.discard().map_err(|e| (at, e)))
        }
    };
    let looked = hold_existing(dir, name, false, rel);
    let verdict = match &looked {
        Ok(held) => Some(guard(held.as_existing())),
        Err(_) => None,
    };
    match removed {
        // No old entry: the guard verdict on the newcomer is the answer, as it
        // always was.
        None => {
            looked?;
            match verdict {
                Some(Err(refused)) => Err(refused),
                _ => Err(io_err(e, place.what, rel)),
            }
        }
        Some(Ok(())) => {
            let newcomer = match &verdict {
                Some(Err(_)) => "not-the-checked-content",
                Some(Ok(())) => "same-as-checked",
                None => "not-looked-at",
            };
            Err(half_done(place, "name-taken", Some(newcomer), None))
        }
        Some(Err((at, discard_error))) => Err(checkpoint_format::error::refusal(
            "fs/name-taken-aside-kept",
            format!(
                "{rel:?} was moved aside to be replaced, and another program created a file \
                 under the same name before the new one could be put there, so it was not put \
                 there. That other file was left alone. The moved-aside file could not be \
                 removed ({}); it is still there, whole, as {at}",
                discard_error.message
            ),
            checkpoint_format::JsonObject::from([
                ("path", JsonValue::from(rel)),
                ("kept_as", JsonValue::from(at.as_str())),
            ]),
        )),
    }
}

/// The error for a replacement whose old entry is gone (deleted, after the
/// guard accepted it) and whose new entry is not at the name. `reason` is
/// `failed` (the placing failed with `os_error`) or `name-taken`.
fn half_done(
    place: &Placement<'_>,
    reason: &str,
    newcomer: Option<&str>,
    os_error: Option<&str>,
) -> CheckpointError {
    let rel = place.rel;
    let (noun, waiting) = match &place.waiting {
        Waiting::Staged(path) => (
            "file",
            format!("The new content is waiting, complete, as {path}."),
        ),
        Waiting::Link(target) => (
            "entry",
            format!("The link to create ({rel} -> {target}) was not created."),
        ),
    };
    let why = match reason {
        "name-taken" => format!(
            "another program created a file under the same name before the new one could be put \
             there, so it was not put there. That other file was left alone ({})",
            match newcomer {
                Some("not-the-checked-content") =>
                    "it is not the content that was checked and removed",
                Some("same-as-checked") => "it has the content that was checked and removed",
                _ => "it could not be looked at",
            }
        ),
        _ => format!(
            "the new one could not be put at its name ({} failed: {})",
            place.what,
            os_error.unwrap_or("unknown error")
        ),
    };
    let mut detail = checkpoint_format::JsonObject::from([
        ("path", JsonValue::from(rel)),
        ("reason", JsonValue::from(reason)),
    ]);
    match &place.waiting {
        Waiting::Staged(path) => detail.set("staged", JsonValue::from(path.as_str())),
        Waiting::Link(target) => detail.set("link_target", JsonValue::from(target.as_str())),
    }
    if let Some(newcomer) = newcomer {
        detail.set("newcomer", JsonValue::from(newcomer));
    }
    checkpoint_format::error::refusal(
        REPLACED_HALF_DONE,
        format!("{rel:?}: the old {noun} was removed from disk, and {why}. {waiting}"),
        detail,
    )
}

impl<D: DirHandle> Aside<'_, D> {
    /// The path the entry can be found at while it is moved aside.
    pub(crate) fn aside_rel(&self) -> String {
        sibling_rel(self.rel, &self.aside)
    }

    /// Put the entry back, attach where it is to `error`, and return `error`.
    /// The handle is closed first (a held handle would keep the entry from
    /// being renamed on some platforms).
    ///
    /// Whatever happens, the error gains ONE sentence that says exactly what
    /// became of the entry: put back under its own name; or kept whole under a
    /// recovery name because its name had been taken; or (neither rename
    /// worked) still at its private name.
    pub(crate) fn give_back(self, mut error: CheckpointError) -> CheckpointError {
        let Aside {
            dir,
            name,
            rel,
            aside,
            held,
            ..
        } = self;
        drop(held);
        let aside_name = OsStr::new(&aside);
        if let Ok(()) = with_reserve(|| dir.rename_noreplace(aside_name, dir, name)) {
            append_sentence(
                &mut error,
                &format!(
                    "While it was checked, {rel} was moved aside under a private name; it \
                     has been put back under its own name, whole and unchanged."
                ),
            );
            return error;
        }
        // The name was taken (or cannot be written to). Keep the entry under a
        // name that says what it is.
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
        let (kept_as, sentence) =
            match with_reserve(|| dir.rename_noreplace(aside_name, dir, OsStr::new(&recovered))) {
                Ok(()) => {
                    let kept_rel = sibling_rel(rel, &recovered);
                    (
                        recovered,
                        format!(
                        "While it was checked, {rel} was moved aside under a private name, and \
                         the name has been taken by another file since, so it could not be put \
                         back there: it is kept, whole and unchanged, as {kept_rel}. The other \
                         file was not touched."
                    ),
                    )
                }
                Err(_) => {
                    let kept_rel = sibling_rel(rel, &aside);
                    (
                        aside.clone(),
                        format!(
                        "While it was checked, {rel} was moved aside under a private name, and \
                         it could not be put back under its own name or given a recovery name: \
                         it is still there, whole and unchanged, as {kept_rel}."
                    ),
                    )
                }
            };
        let kept_rel = sibling_rel(rel, &kept_as);
        append_sentence(&mut error, &sentence);
        error
            .detail
            .set("kept_as", JsonValue::from(kept_rel.as_str()));
        error
    }

    /// The step succeeded: remove the moved-aside entry (through the handle it
    /// was looked at by, where the platform can).
    pub(crate) fn discard(self) -> Result<(), CheckpointError> {
        self.discard_counted().map(drop)
    }

    /// [`Self::discard`], saying what went with the entry.
    pub(crate) fn discard_counted(self) -> Result<Unlinked, CheckpointError> {
        let Aside {
            dir,
            aside,
            held,
            rel,
            how,
            ..
        } = self;
        // The window a crash can leave a moved-aside file in (proven by
        // `ws new --recycle`'s crash suite: its resume removes such a file
        // only when it is the rescued copy of a file it was removing).
        checkpoint_format::seam::crash_point("fs:aside-checked-before-unlink");
        let removed = match &held {
            Held::File(file) => unlink_opened(dir, OsStr::new(&aside), file, how),
            _ => unlink_named(dir, OsStr::new(&aside), how),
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
    #[cfg(target_os = "linux")]
    fn only_an_unknown_flag_means_the_filesystem_cannot_rename_without_replacing() {
        use rustix::io::Errno;
        for unsupported in [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP] {
            assert!(noreplace_unsupported(&io::Error::from_raw_os_error(
                unsupported.raw_os_error()
            )));
        }
        for other in [1, 2, 13, 17, 18, 20, 21, 30] {
            assert!(
                !noreplace_unsupported(&io::Error::from_raw_os_error(other)),
                "errno {other}"
            );
        }
    }

    /// macOS: no error selects the in-place path, not even the ones that
    /// mean "not supported" (review of the macOS backend design, finding 6).
    #[test]
    #[cfg(not(target_os = "linux"))]
    fn no_error_means_the_filesystem_cannot_rename_without_replacing() {
        use rustix::io::Errno;
        for errno in [
            Errno::INVAL,
            Errno::NOSYS,
            Errno::NOTSUP,
            Errno::OPNOTSUPP,
            Errno::EXIST,
        ] {
            assert!(!noreplace_unsupported(&io::Error::from_raw_os_error(
                errno.raw_os_error()
            )));
        }
    }
}
