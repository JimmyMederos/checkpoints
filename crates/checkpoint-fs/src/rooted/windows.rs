//! What only the Windows backend can say about an entry of a rooted tree:
//! its NTFS facts with the change journal's word (B3), and its owner (B4).
//! Reached through the same validated, handle-relative walk as every other
//! read, so a link, junction or bind link on the way is refused as it is
//! there.

use std::ffi::OsStr;
use std::io;

use checkpoint_format::CheckpointError;

use super::{is_absent, RootedDir};
use crate::backend::windows_impl::{NtfsFacts, WinDir};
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
