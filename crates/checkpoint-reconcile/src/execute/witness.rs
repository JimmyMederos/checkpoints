//! THE WITNESSES: what a restore is allowed to delete or replace is what its
//! rescue holds, so each path the plan will touch is looked at BEFORE the
//! rescue is taken and looked at again, through an open handle, immediately
//! before the unlink or the replacing rename. A path that is not what the
//! first look saw is not touched: whatever it holds now is in no rescue.
//!
//! Why before, not after. A look taken after the rescue could miss an edit
//! made between the rescue's read of the file and the look: the file would
//! then be witnessed in a state the rescue never saw. A look taken before can
//! only be stale in the safe direction (an edit between the look and the
//! rescue's read is in the rescue AND makes the later check refuse, which
//! costs a re-run, never a file).
//!
//! The mechanism is the one `ws reclaim` uses for the same problem
//! (`checkpoint-workspace` `reclaim/delete.rs`, docs/HAZARDS.md H5): a stat
//! stamp (size, mtime, ctime, inode, device, mode) compared on the file itself
//! right before the unlink, a content hash where the stamp cannot settle it,
//! and the same racy margin (`DEFAULT_RACY_MARGIN`, 2 s: FAT's granularity is
//! the coarsest in use). It differs where this executor must: it is reached
//! through the rooted authority, the check is made on the handle the removal
//! or replacement acts on, and a file with no witness at all (created after
//! the rescue) is refused, not skipped.
//!
//! Where a stamp is not enough a hash is taken at witness time and compared
//! at check time (on the open file): the file was modified within the margin
//! before the look (a later write in the same timestamp tick would leave the
//! stamp as it is), the file has other hard links (a link's removal moves the
//! change time), and always where the platform gives no change time (Windows:
//! NTFS defers the write-time update of a file with a writer still open, so
//! the stamp can lag a write the content already has).

use std::collections::HashMap;
use std::io::{Read, Seek};

use checkpoint_capture::StatStamp;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{EntryKind, Existing, PlatformRootedDir};

use super::refuse;
use super::RestorePlan;

/// What one path was when it was looked at.
#[derive(Debug, Clone)]
enum PathWitness {
    /// A regular file: its stamp and, where the stamp cannot settle it, the
    /// digest of its bytes.
    File {
        stamp: Option<StatStamp>,
        hash: Option<String>,
    },
    /// A symbolic link, by its target.
    Link { target: String },
    /// A special file (FIFO, socket, device): there is nothing to compare.
    Other,
}

/// The witnesses of one restore run, taken before its rescue.
#[derive(Debug, Clone, Default)]
pub(crate) struct Witnesses {
    by_path: HashMap<String, PathWitness>,
}

/// Every path the plan will delete, replace or write, as looked at now.
/// Paths that are absent or directories get no witness: an absent path
/// has nothing to lose and a directory is never removed by this executor.
pub(crate) fn collect(
    rooted: &PlatformRootedDir,
    plan: &RestorePlan,
) -> Result<Witnesses, CheckpointError> {
    let mut by_path = HashMap::new();
    let paths = plan
        .delete_paths
        .iter()
        .map(String::as_str)
        .chain(plan.entries.iter().map(|e| e.path()));
    let now_ns = checkpoint_capture::stat_cache::now_ns();
    let margin_ns = checkpoint_capture::DEFAULT_RACY_MARGIN.as_nanos() as i128;
    for rel in paths {
        if by_path.contains_key(rel) {
            continue;
        }
        // A path the authority cannot even reach (a parent that is a link, a
        // file where a directory should be) gets no witness; the passes that
        // act on it refuse it on their own terms before changing anything.
        let Ok(Some(meta)) = rooted.metadata(rel) else {
            continue;
        };
        let witness = match meta.kind {
            EntryKind::File => {
                let Ok(Some(file)) = rooted.open_regular_file(rel) else {
                    continue;
                };
                file_witness(&file, now_ns, margin_ns).map_err(|e| {
                    refuse(
                        "restore/witness-failed",
                        format!("could not look at {rel} before the rescue: {e}"),
                        JsonObject::from([("path", JsonValue::from(rel))]),
                    )
                })?
            }
            EntryKind::Symlink => match rooted.symlink_target(rel) {
                Ok(Some(target)) => PathWitness::Link { target },
                _ => continue,
            },
            EntryKind::Other => PathWitness::Other,
            EntryKind::Dir | EntryKind::Unknown => continue,
        };
        by_path.insert(rel.to_string(), witness);
    }
    Ok(Witnesses { by_path })
}

fn file_witness(
    file: &std::fs::File,
    now_ns: i128,
    margin_ns: i128,
) -> std::io::Result<PathWitness> {
    let md = file.metadata()?;
    let stamp = StatStamp::of(&md);
    let racy = stamp.is_none_or(|s| s.newest_ns() >= now_ns - margin_ns);
    #[cfg(unix)]
    let linked = {
        use std::os::unix::fs::MetadataExt;
        md.nlink() > 1
    };
    #[cfg(not(unix))]
    let linked = false;
    let hash = if racy || linked || !cfg!(unix) {
        Some(hash_open_file(file)?)
    } else {
        None
    };
    Ok(PathWitness::File { stamp, hash })
}

/// The digest of an open file's bytes from the start, through a duplicate of
/// the handle (the caller's own position is not moved).
fn hash_open_file(file: &std::fs::File) -> std::io::Result<String> {
    use sha2::Digest;
    let mut reader = file.try_clone()?;
    reader.seek(std::io::SeekFrom::Start(0))?;
    let mut hasher = sha2::Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hasher.update(&chunk[..n]);
    }
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// What the check found wrong with a path.
enum Mismatch {
    /// Nothing was seen there before the rescue: it appeared after.
    New,
    /// It was there, and it is not what was seen.
    Changed,
}

impl Witnesses {
    /// May `rel`, which is `existing` now, be removed or replaced? `Ok` only if
    /// there is nothing there, or it is what was rescued. The caller has the
    /// entry open and acts on it immediately after.
    pub(crate) fn check(
        &self,
        rooted: &PlatformRootedDir,
        rel: &str,
        existing: Existing<'_>,
        what_next: &str,
        resolve_with: &str,
    ) -> Result<(), CheckpointError> {
        let found = match existing {
            // Nothing to lose; a directory has its own refusal in the pass.
            Existing::Absent | Existing::Directory => return Ok(()),
            Existing::File(file) => match self.by_path.get(rel) {
                None => Err(Mismatch::New),
                Some(PathWitness::File { stamp, hash }) => {
                    file_unchanged(file, stamp.as_ref(), hash.as_deref())
                }
                Some(_) => Err(Mismatch::Changed),
            },
            Existing::Link => match self.by_path.get(rel) {
                None => Err(Mismatch::New),
                Some(PathWitness::Link { target }) => match rooted.symlink_target(rel) {
                    Ok(Some(now)) if &now == target => Ok(()),
                    _ => Err(Mismatch::Changed),
                },
                Some(_) => Err(Mismatch::Changed),
            },
            Existing::Other => match self.by_path.get(rel) {
                None => Err(Mismatch::New),
                Some(PathWitness::Other) => Ok(()),
                Some(_) => Err(Mismatch::Changed),
            },
        };
        let Err(mismatch) = found else { return Ok(()) };
        let how = match mismatch {
            Mismatch::New => "was created after the rescue was taken",
            Mismatch::Changed => "was changed after the rescue was taken",
        };
        Err(refuse(
            "restore/changed-after-rescue",
            format!(
                "refusing to {what_next} {rel}: it {how}, so what it holds now is in no rescue. \
                 It was NOT touched. The restore stops here and its record stays; {resolve_with} \
                 takes a new rescue that includes it and carries on"
            ),
            JsonObject::from([("path", JsonValue::from(rel))]),
        ))
    }
}

/// Is the open file still what the witness saw?
fn file_unchanged(
    file: &std::fs::File,
    stamp: Option<&StatStamp>,
    hash: Option<&str>,
) -> Result<(), Mismatch> {
    let Ok(md) = file.metadata() else {
        return Err(Mismatch::Changed);
    };
    match hash {
        // The content decides: the same bytes lose nothing, whatever the
        // times say, and different bytes do, whatever the times say.
        Some(hash) => match hash_open_file(file) {
            Ok(now) if now == hash => Ok(()),
            _ => Err(Mismatch::Changed),
        },
        // The stamp decides, field for field. A change of the change time
        // alone (a chmod, another name of a hard link going) is not proof
        // either way, so it refuses.
        None => match (stamp, StatStamp::of(&md)) {
            (Some(was), Some(now)) if *was == now => Ok(()),
            _ => Err(Mismatch::Changed),
        },
    }
}
