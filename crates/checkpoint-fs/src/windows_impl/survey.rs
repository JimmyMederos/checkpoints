//! What a workspace removal would refuse or lose in a tree, looked for over
//! the WHOLE tree before anything in it is touched (Windows parity PR 4).
//!
//! The removal itself refuses a bind link, a case-sensitive folder and a
//! reparse point that is not a link when it meets one (DESIGN B6), which can
//! be half way through. A reclaim that can refuse must refuse while the tree
//! is whole, so this asks every entry first, with the removal's own checks.
//! It opens each for its attributes only, so it disturbs no program and reads
//! no file.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::sync::{Arc, Mutex};

use checkpoint_format::CheckpointError;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

use super::pool::{drain, lock};
use super::workspace::{self, Kind};
use super::{nt_open_reparse, Reparse, WinDir, FILE_OPEN};
use crate::backend::{DirHandle, NameCrossing, WorkspaceRefusal};
use crate::path::validate_rel_path;

/// The most entries of a kind that are kept by name.
const SAMPLES: usize = 5;

/// The most streams of a tree that are kept one by one.
pub const STREAM_MARKS: usize = 1000;

/// Some of a tree's entries: how many, and the first few by path.
#[derive(Debug)]
pub struct Sampled<T> {
    pub entries: u64,
    /// Up to five, in the order of their paths.
    pub sample: Vec<(String, T)>,
}

impl<T> Default for Sampled<T> {
    fn default() -> Self {
        Sampled {
            entries: 0,
            sample: Vec::new(),
        }
    }
}

impl<T> Sampled<T> {
    pub(super) fn add(&mut self, path: &str, what: T) {
        self.entries += 1;
        let at = self
            .sample
            .partition_point(|(other, _)| other.as_str() <= path);
        if at < SAMPLES {
            self.sample.insert(at, (path.to_string(), what));
            self.sample.truncate(SAMPLES);
        }
    }
}

/// What the survey of a tree found.
#[derive(Debug, Default)]
pub struct TreeSurvey {
    /// Every entry below the tree's top.
    pub entries: u64,
    /// What a removal refuses, with the refusal it would give.
    pub refused: Sampled<CheckpointError>,
    /// What could not be looked at. Not refused, and not fine either.
    pub unread: Sampled<CheckpointError>,
    /// Entries that carry named data streams besides `Zone.Identifier`, which
    /// no checkpoint holds, and the streams of each.
    pub streams: Sampled<Vec<String>>,
    /// Two surveys that saw the same streams on the same paths have the same
    /// one, in whatever order they went: the sum of one digest for each.
    pub streams_seen: [u64; 4],
    /// The first word of each of those digests, to tell whether another look
    /// saw a stream that this one did not. With more than [`STREAM_MARKS`]
    /// there are too many, and this is not all of them.
    pub stream_marks: BTreeSet<u64>,
}

struct Node {
    dir: WinDir,
    /// Relative to the tree, `/`-separated; empty for its top.
    path: String,
    /// At or under a path the removal rescues nothing from.
    disposable: bool,
}

enum Job {
    Top(Node),
    Entry(Arc<Node>, OsString),
}

struct Survey<'a> {
    disposable: &'a (dyn Fn(&str) -> bool + Sync),
    found: Mutex<TreeSurvey>,
}

/// Look at every entry of the tree `root`. `disposable` says whether a path
/// is the top of something the removal deletes without rescue, where a name
/// no checkpoint can spell is deletable all the same (DESIGN B6f).
pub(crate) fn survey(
    root: &WinDir,
    disposable: &(dyn Fn(&str) -> bool + Sync),
    workers: usize,
) -> TreeSurvey {
    let survey = Survey {
        disposable,
        found: Mutex::default(),
    };
    let top = root.try_clone().and_then(|dir| {
        // This has the process shown placeholders, before any entry is opened.
        workspace::check_root(&dir)?;
        let streams = workspace::named_streams(&dir.file)?;
        Ok((dir, streams))
    });
    match top {
        Err(e) => survey.failed(".", e),
        Ok((dir, streams)) => {
            survey.streams(".", streams);
            let node = Node {
                dir,
                path: String::new(),
                disposable: false,
            };
            drain(workers.clamp(1, 64), Job::Top(node), &|job| match job {
                Job::Top(node) => survey.list(node),
                Job::Entry(parent, name) => survey.entry(&parent, &name),
            });
        }
    }
    survey.found.into_inner().unwrap_or_else(|e| e.into_inner())
}

impl Survey<'_> {
    /// The entries of a folder that passed its own checks, as jobs.
    fn list(&self, node: Node) -> Vec<Job> {
        match node.dir.entries() {
            Err(e) => {
                let path = if node.path.is_empty() {
                    "."
                } else {
                    &node.path
                };
                self.failed(path, e);
                Vec::new()
            }
            Ok(entries) => {
                lock(&self.found).entries += entries.len() as u64;
                let parent = Arc::new(node);
                entries
                    .into_iter()
                    .map(|entry| Job::Entry(parent.clone(), entry.name))
                    .collect()
            }
        }
    }

    /// One entry; a folder's own entries come back.
    fn entry(&self, parent: &Node, name: &OsStr) -> Vec<Job> {
        let shown = name.to_string_lossy();
        let path = match parent.path.as_str() {
            "" => shown.into_owned(),
            above => format!("{above}/{shown}"),
        };
        let disposable = parent.disposable || (self.disposable)(&path);
        let bad_name = match name.to_str() {
            None => {
                let why = "the name is not valid Unicode, so ckpt cannot remove it";
                Some(crate::error::path_invalid(&path, why))
            }
            Some(name) if !disposable => validate_rel_path(name).err(),
            Some(_) => None,
        };
        if let Some(error) = bad_name {
            // Refused once, whatever else it is, with all that is in it.
            lock(&self.found).refused.add(&path, error);
            return Vec::new();
        }
        match look(&parent.dir, name) {
            Ok(None) => Vec::new(),
            Ok(Some((streams, folder))) => {
                self.streams(&path, streams);
                folder.map_or_else(Vec::new, |dir| {
                    self.list(Node {
                        dir,
                        path,
                        disposable,
                    })
                })
            }
            // Gone since the listing.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                self.failed(&path, e);
                Vec::new()
            }
        }
    }

    fn streams(&self, path: &str, streams: Vec<String>) {
        if !streams.is_empty() {
            // `:name:$DATA`, as the kernel spells it.
            let plain = |name: String| {
                let name = name.strip_prefix(':').unwrap_or(&name);
                // The type; Windows does not fix its case.
                name.rsplit_once(':')
                    .map_or(name, |(name, _)| name)
                    .to_string()
            };
            let streams: Vec<String> = streams.into_iter().map(plain).collect();
            let mut found = lock(&self.found);
            for stream in &streams {
                // No path and no stream name holds a `:`.
                let digest = checkpoint_format::Sha256::digest(format!("{path}:{stream}"));
                let words = digest.as_chunks::<8>().0;
                for (sum, word) in found.streams_seen.iter_mut().zip(words) {
                    *sum = sum.wrapping_add(u64::from_le_bytes(*word));
                }
                if found.stream_marks.len() <= STREAM_MARKS {
                    found.stream_marks.insert(u64::from_le_bytes(words[0]));
                }
            }
            found.streams.add(path, streams);
        }
    }

    fn failed(&self, path: &str, error: io::Error) {
        let refused = error.get_ref().is_some_and(|inner| {
            inner.downcast_ref::<WorkspaceRefusal>().is_some()
                || matches!(
                    inner.downcast_ref::<NameCrossing>(),
                    Some(NameCrossing::Crossed)
                )
        });
        let error = crate::error::io(error, "look at the entry before a removal", path);
        let mut found = lock(&self.found);
        if refused {
            found.refused.add(path, error);
        } else {
            found.unread.add(path, error);
        }
    }
}

/// The entry's streams, and the folder to go on in; none for a link.
fn look(dir: &WinDir, name: &OsStr) -> io::Result<Option<(Vec<String>, Option<WinDir>)>> {
    let file = nt_open_reparse(
        dir.raw(),
        name,
        FILE_READ_ATTRIBUTES,
        FILE_OPEN,
        0,
        Reparse::OpenTheLink,
    )?;
    let (attributes, tag) = workspace::attribute_tag(&file)?;
    let kind = workspace::kind_from(attributes, tag)?;
    if kind == Kind::Link {
        return Ok(None);
    }
    let streams = workspace::named_streams(&file)?;
    if kind == Kind::File {
        return Ok(Some((streams, None)));
    }
    let folder = dir.open_subdir_read(name)?;
    workspace::check_dir(&folder)?;
    Ok(Some((streams, Some(folder))))
}
