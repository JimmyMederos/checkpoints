//! Read-only case probing for an APFS volume without a usable local entry.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::StdDir;
use crate::apfs::ApfsNamePolicy;
use crate::backend::DirHandle;

impl StdDir {
    /// The APFS comparison policy for this held directory.
    pub(crate) fn apfs_name_policy(&self) -> Option<ApfsNamePolicy> {
        let stat = rustix::fs::fstatfs(&self.file).ok()?;
        if !stat
            .f_fstypename
            .starts_with(&[b'a' as _, b'p' as _, b'f' as _, b's' as _, 0])
        {
            return None;
        }
        let folds = self.case_probe().or_else(|| self.apfs_case_from_parents());
        Some(ApfsNamePolicy::new(folds == Some(false)))
    }

    fn apfs_case_from_parents(&self) -> Option<bool> {
        let mut child = self.try_clone().ok()?;
        let volume = (child.identity().ok()?.device, child.mount_tag().ok()??);
        // Bound the walk even if the ancestor topology keeps changing.
        for _ in 0..4096 {
            let child_id = child.identity().ok()?;
            let parent = child.open_parent().ok()?;
            let parent_id = parent.identity().ok()?;
            if child_id == parent_id
                || parent_id.device != volume.0
                || parent.mount_tag().ok()?.as_ref() != Some(&volume.1)
            {
                break;
            }
            // F_GETPATH supplies only a basename candidate. The comparison
            // uses the opened parent, and witnesses the candidate before and
            // after probing. No ambient path is opened.
            if let Some(folds) = probe_child_name(&parent, &child) {
                return Some(folds);
            }
            child = parent;
        }
        None
    }
}

fn probe_child_name(parent: &StdDir, child: &StdDir) -> Option<bool> {
    let path = rustix::fs::getpath(&child.file).ok()?;
    let name = Path::new(OsStr::from_bytes(path.to_bytes())).file_name()?;
    let text = name.to_str()?;
    let flipped = super::flip_ascii_case(text);
    if flipped == text {
        return None;
    }
    let child_id = child.identity().ok()?;
    let names_child =
        || parent.open_subdir(name).and_then(|dir| dir.identity()).ok() == Some(child_id);
    if !names_child() {
        return None;
    }
    let folds = match parent.symlink_metadata(OsStr::new(&flipped)) {
        Ok(meta) => meta.facts?.inode? == child_id.inode,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return None,
    };
    names_child().then_some(folds)
}
