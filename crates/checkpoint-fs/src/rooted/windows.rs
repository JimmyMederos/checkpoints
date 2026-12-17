//! What only the Windows backend can say about an entry of a rooted tree:
//! its NTFS facts with the change journal's word (B3), and its owner (B4);
//! and which processes hold the tree (B7, B13).
//! Reached through the same validated, handle-relative walk as every other
//! read, so a link, junction or bind link on the way is refused as it is
//! there.

use std::ffi::OsStr;
use std::io;

use checkpoint_format::CheckpointError;

use super::{is_absent, ChildName, RootedDir};
use crate::backend::windows_impl::{
    anything_open, changes, newest_write, scan_everything, scan_removal_blockers, survey,
    survey_for_adoption, AdoptionSurvey, HolderAnswer, HolderOptions, NewestWrite, NtfsFacts,
    OpenCheck, RemovalCheck, TreeChanges, TreeSurvey, UsnJournal, WinDir,
};
use crate::backend::HandleIdentity;
use crate::error::io as io_err;
use crate::path::validate_rel_path;

impl RootedDir<WinDir> {
    /// [`NtfsFacts`] of the entry at `rel` itself (a link is not followed),
    /// or of the root for `""`. `Ok(None)`: absent.
    pub fn ntfs_facts(&self, rel: &str) -> Result<Option<NtfsFacts>, CheckpointError> {
        self.entry_answer(
            rel,
            "NTFS facts",
            WinDir::ntfs_facts,
            WinDir::entry_ntfs_facts,
        )
    }

    /// The owner SID of the entry at `rel` itself, or of the root for `""`.
    /// `Ok(None)`: absent. Whether it is this user's:
    /// [`crate::windows_owner_is_mine`].
    pub fn owner_sid(&self, rel: &str) -> Result<Option<String>, CheckpointError> {
        self.entry_answer(rel, "owner", WinDir::owner_sid, WinDir::entry_owner_sid)
    }

    /// Is this directory, in one made private
    /// ([`Self::create_private_child_root`]), given exactly what that passes
    /// on, and nothing else? `fs/private-dir-changed` if not. Every folder
    /// between the two has to be asked as well.
    pub fn check_within_private(&self) -> Result<(), CheckpointError> {
        self.root
            .check_within_private()
            .map_err(|e| io_err(e, "check the private directory", "<root>"))
    }

    /// Where the held root is now, in the form that [`crate::ntfs::real_path`]
    /// gives a path.
    pub fn real_path(&self) -> Result<std::path::PathBuf, CheckpointError> {
        let path = self
            .root
            .drive_path()
            .map_err(|e| io_err(e, "read the root's path from its handle", "<root>"))?;
        let plain = path.to_str().and_then(crate::ntfs::plain_from_verbatim);
        Ok(plain.map_or(path, std::path::PathBuf::from))
    }

    /// Which processes hold this tree (B7): every entry is asked. Costs
    /// milliseconds an entry, spread over `options.workers` threads, and
    /// leaves no handle behind. This process is not looked for.
    ///
    /// Evidence, not a lock: a process may open the tree right after. Follow
    /// it with the rename, which Windows refuses while anything beneath the
    /// tree is open.
    pub fn holders(&self, options: HolderOptions) -> HolderAnswer {
        scan_everything(&self.root, options)
    }

    /// Would a process stop a removal of this tree half way (B13): a program
    /// that writes to a file, has one mapped for writing, runs or has loaded
    /// one, has one or a stream of it open without sharing deletes, or uses a
    /// directory? A few microseconds a file.
    ///
    /// Not found: a program that only reads a file and shares everything, or
    /// that reads or WRITES a named stream of a file and shares everything.
    /// So the answer is never [`HolderAnswer::Free`].
    pub fn removal_blockers(&self, options: HolderOptions) -> RemovalCheck {
        scan_removal_blockers(&self.root, options)
    }

    /// Is a handle open on the folder `name` in this one, or on anything
    /// beneath it? Milliseconds, however large the tree. `expected` is the
    /// folder that is meant. This process's own handles beneath it count, and
    /// so does its working directory; those on the folder itself do not.
    ///
    /// Not [`HolderAnswer::Free`]: a program can use a tree without a handle.
    /// The module of [`OpenCheck`] says which, and [`Self::removal_blockers`]
    /// finds those of them that could change something.
    pub fn child_open_check(
        &self,
        name: &str,
        expected: HandleIdentity,
        retry: std::time::Duration,
    ) -> Result<OpenCheck, CheckpointError> {
        let os = ChildName::Checked(name).name()?;
        Ok(anything_open(&self.root, os, expected, retry))
    }

    /// The newest last write beneath the folders `roots` (relative to this
    /// one), links and junctions neither entered nor counted.
    pub fn newest_write(&self, roots: &[String], workers: usize) -> NewestWrite {
        newest_write(&self.root, roots, workers)
    }

    /// The named data streams of the entry at `rel` that no checkpoint holds
    /// (`Zone.Identifier` apart). `Ok(None)`: absent.
    pub fn unsaved_streams(&self, rel: &str) -> Result<Option<Vec<String>>, CheckpointError> {
        self.entry_answer(
            rel,
            "named streams",
            WinDir::unsaved_streams,
            WinDir::entry_unsaved_streams,
        )
    }

    /// What a workspace removal of this tree would refuse or lose (DESIGN B6),
    /// asked of every entry while the tree is whole. `disposable` says whether
    /// a path (relative, `/`-separated) is the top of something removed
    /// without rescue.
    pub fn survey_for_removal(
        &self,
        disposable: &(dyn Fn(&str) -> bool + Sync),
        workers: usize,
    ) -> TreeSurvey {
        survey(&self.root, disposable, workers)
    }

    /// What speaks against making this tree a workspace: what a removal of it
    /// would refuse, entries another account owns, and entries below the top
    /// that `theirs` (given the path, and whether it is a folder) calls
    /// somebody else's.
    pub fn survey_for_adoption(
        &self,
        theirs: &(dyn Fn(&str, bool) -> bool + Sync),
        workers: usize,
    ) -> AdoptionSurvey {
        survey_for_adoption(&self.root, theirs, workers)
    }

    /// When the tree last changed, and how far the volume's change journal
    /// was (DESIGN B8), with the entries another account owns.
    pub fn tree_changes(&self, workers: usize) -> TreeChanges {
        changes(&self.root, workers)
    }

    /// The volume this directory is on, and its change journal, if it keeps
    /// one.
    pub fn change_journal(&self) -> Result<(u64, Option<UsnJournal>), CheckpointError> {
        let facts = self
            .root
            .ntfs_facts()
            .map_err(|e| io_err(e, "ask the volume's change journal", "."))?;
        Ok((facts.volume, facts.journal))
    }

    /// [`Self::remove_empty_workspace_child_dir`] for the direct child `name`
    /// that [`Self::create_private_child_root`] made: it goes only if it is
    /// still private, which the handle that deletes it is asked.
    pub fn remove_empty_private_child_dir(&self, name: &str) -> Result<(), CheckpointError> {
        let os = ChildName::Checked(name).name()?;
        self.root
            .remove_private_dir(os)
            .map_err(|e| io_err(e, "rmdir", name))
    }

    fn entry_answer<T>(
        &self,
        rel: &str,
        what: &'static str,
        of_root: impl Fn(&WinDir) -> io::Result<T>,
        of_entry: impl Fn(&WinDir, &OsStr) -> io::Result<T>,
    ) -> Result<Option<T>, CheckpointError> {
        if rel.is_empty() {
            return of_root(&self.root)
                .map(Some)
                .map_err(|e| io_err(e, what, "<root>"));
        }
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(None);
        };
        match of_entry(&dir, OsStr::new(last)) {
            Ok(answer) => Ok(Some(answer)),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, what, rel)),
        }
    }
}
