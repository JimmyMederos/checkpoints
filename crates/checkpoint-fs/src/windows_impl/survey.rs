//! What a workspace removal would refuse or lose in a tree, looked for over
//! the WHOLE tree before anything in it is touched (Windows parity PR 4).
//!
//! The removal itself refuses a bind link, a case-sensitive folder and a
//! reparse point that is not a link when it meets one (DESIGN B6), which can
//! be half way through. A reclaim that can refuse must refuse while the tree
//! is whole, so this asks every entry first, with the removal's own checks.
//! It opens each for its attributes only, so it disturbs no program and reads
//! no file.

use std::ffi::{OsStr, OsString};
use std::io;
use std::sync::{Arc, Mutex};

use checkpoint_format::CheckpointError;
use windows_sys::Wdk::Storage::FileSystem::RtlSetProcessPlaceholderCompatibilityMode;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

use super::pool::{drain, lock};
use super::workspace::{self, Kind};
use super::{nt_open_reparse, Reparse, WinDir, FILE_OPEN};
use crate::backend::{DirHandle, NameCrossing, WorkspaceRefusal};
use crate::path::validate_rel_path;

/// PHCM_EXPOSE_PLACEHOLDERS (ntifs.h).
const EXPOSE_PLACEHOLDERS: i8 = 2;
/// The most entries of a kind that are kept by name.
const SAMPLES: usize = 5;
/// FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: the
/// content is not on this disk. Only a filter sets them.
const RECALL: u32 = 0x0004_0000 | 0x0040_0000;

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
    fn add(&mut self, path: &str, what: T) {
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
    see_placeholders();
    let survey = Survey {
        disposable,
        found: Mutex::default(),
    };
    let top = root.try_clone().and_then(|dir| {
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

/// Windows can hide from a program that a file is a cloud placeholder (it then
/// looks like any other), depending on what it takes the program for. From
/// here on this process is shown them, in the removal that follows too.
fn see_placeholders() {
    // Safety: takes a value and changes only this process's own setting.
    unsafe { RtlSetProcessPlaceholderCompatibilityMode(EXPOSE_PLACEHOLDERS) };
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
        match name.to_str() {
            None => {
                let why = "the name is not valid Unicode, so ckpt cannot remove it";
                let error = crate::error::path_invalid(&path, why);
                lock(&self.found).refused.add(&path, error);
            }
            Some(name) if !disposable => {
                if let Err(error) = validate_rel_path(name) {
                    lock(&self.found).refused.add(&path, error);
                }
            }
            Some(_) => {}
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
                name.strip_suffix(":$DATA").unwrap_or(name).to_string()
            };
            let streams = streams.into_iter().map(plain).collect();
            lock(&self.found).streams.add(path, streams);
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

/// What the entry is; a refusal for one whose content is elsewhere, whether or
/// not its filter shows the tag.
fn kind_on_this_disk(attributes: u32, tag: u32) -> io::Result<Kind> {
    let kind = workspace::kind_from(attributes, tag)?;
    if kind != Kind::Link && attributes & RECALL != 0 {
        return Err(WorkspaceRefusal::ReparseTag(tag).into_io());
    }
    Ok(kind)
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
    let kind = kind_on_this_disk(attributes, tag)?;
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

#[cfg(test)]
mod tests {
    use windows_sys::Wdk::Storage::FileSystem::RtlQueryProcessPlaceholderCompatibilityMode;

    use super::*;

    #[test]
    fn a_survey_is_shown_placeholders() {
        // Safety: takes a value and changes only this process's own setting
        // (PHCM_DISGUISE_PLACEHOLDER: what Windows gives a program it does not
        // know).
        unsafe { RtlSetProcessPlaceholderCompatibilityMode(1) };
        let dir = std::env::temp_dir().join(format!("ckpt-survey-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        survey(&WinDir::open_root(&dir).unwrap(), &|_| false, 1);
        std::fs::remove_dir(&dir).unwrap();
        // Safety: reads this process's own setting.
        let mode = unsafe { RtlQueryProcessPlaceholderCompatibilityMode() };
        assert_eq!(mode, EXPOSE_PLACEHOLDERS);
    }

    /// Only a filter can set these attributes, so no test file has them.
    #[test]
    fn an_entry_whose_content_is_elsewhere_is_refused_without_a_tag_too() {
        const ORDINARY: u32 = 0x80;
        const FOLDER: u32 = 0x10;
        for recall in [0x0004_0000, 0x0040_0000] {
            for attributes in [ORDINARY, FOLDER] {
                assert!(kind_on_this_disk(attributes, 0).is_ok());
                let refused = kind_on_this_disk(attributes | recall, 0).err().unwrap();
                let refused = refused.get_ref().unwrap();
                assert!(refused.downcast_ref::<WorkspaceRefusal>().is_some());
            }
        }
    }
}
