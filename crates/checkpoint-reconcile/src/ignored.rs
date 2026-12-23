//! What a plan does NOT look at: content that the checkpoint's own ignore
//! rules cover, or the ones in the directory now.
//!
//! A restore never deletes an ignored path, so the plan needs nothing from it
//! but the fact that it is there, and an outermost ignored path says that for
//! everything below it. It is therefore not entered, read or judged by name:
//! a directory nobody may read, a name no checkpoint can hold and gigabytes
//! of build output are as harmless to a plan as they are to `save`.
//!
//! The exception is a path the checkpoint HOLDS although its rules cover it (a
//! rescue records such a path when a restore replaces it). The plan writes
//! there, so it has to see what is there now: the path and the directories
//! above it are looked at like any other, and only their siblings are left
//! out.
//!
//! Both sets of rules count for a restore. What the checkpoint's own ones
//! cover it never had an opinion on. What the current `.ckptignore` covers, or
//! what is detected build output where there is none, no save has kept since,
//! so nothing would bring it back once it is deleted. A comparison (`diff`)
//! goes by the checkpoint's rules alone.

use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;

use checkpoint_capture::{is_ignored, IgnoreSet};
use checkpoint_format::CheckpointError;
use checkpoint_fs::apfs::{widest_case_key, ApfsNamePolicy};

use crate::manifest::{ManifestEntry, TreeManifest};

/// The traversal predicate of one observation, and what it left out.
pub struct IgnoredPaths<'a> {
    source: &'a TreeManifest,
    undo_written: &'a [ManifestEntry],
    ignore: IgnoreSet,
    fold: bool,
    /// Every path the checkpoint holds and every directory above one. Built
    /// when the first ignored path is met.
    held: OnceCell<HashSet<String>>,
    left_out: RefCell<Vec<String>>,
}

impl<'a> IgnoredPaths<'a> {
    /// `current`: the patterns of the destination's own `.ckptignore`.
    /// `fold`: the destination may open one name under another spelling, so a
    /// path the checkpoint holds is looked for under every such spelling.
    pub fn new(
        source: &'a TreeManifest,
        current: &[String],
        apfs: Option<ApfsNamePolicy>,
        fold: bool,
    ) -> Self {
        Self {
            source,
            undo_written: &[],
            ignore: rules(source.ignore_patterns(), apfs).with_patterns(current),
            fold: fold || apfs.is_some(),
            held: OnceCell::new(),
            left_out: RefCell::new(Vec::new()),
        }
    }

    /// Look at these as well ([`written_in_place_of_a_file`]).
    pub fn and_written(mut self, undo_written: &'a [ManifestEntry]) -> Self {
        self.undo_written = undo_written;
        self
    }

    /// Does the walk look at `path`? Asked once per entry, top down: nothing
    /// below a path answered `false` is asked about.
    pub fn looks_at(&self, path: &str) -> bool {
        if !is_ignored(path, &self.ignore) || self.held().contains(&self.key(path)) {
            return true;
        }
        self.left_out.borrow_mut().push(path.to_string());
        false
    }

    /// The outermost ignored paths that were not looked at.
    pub fn into_left_out(self) -> Vec<String> {
        self.left_out.into_inner()
    }

    fn key(&self, path: &str) -> String {
        if self.fold {
            widest_case_key(path)
        } else {
            path.to_string()
        }
    }

    fn held(&self) -> &HashSet<String> {
        self.held.get_or_init(|| {
            let mut held = HashSet::new();
            for entry in self.source.entries().iter().chain(self.undo_written) {
                let mut path = entry.path();
                // An ancestor already there has all of its own there too.
                while held.insert(self.key(path)) {
                    match path.rsplit_once('/') {
                        Some((parent, _)) => path = parent,
                        None => break,
                    }
                }
            }
            held
        })
    }
}

/// What a stopped restore of `target` wrote below a path where `rescue`, taken
/// before it began, has a file or a link. No directory was there then, so
/// nothing below it is older than that restore.
pub fn written_in_place_of_a_file(
    rescue: &TreeManifest,
    target: &TreeManifest,
) -> Vec<ManifestEntry> {
    let replaces_a_file = |entry: &&ManifestEntry| {
        let path = entry.path();
        path.match_indices('/')
            .any(|(at, _)| rescue.contains(&path[..at]))
    };
    let written = target.entries().iter().filter(replaces_a_file);
    written.cloned().collect()
}

/// `patterns` as the destination compares names.
pub fn rules(patterns: &[String], apfs: Option<ApfsNamePolicy>) -> IgnoreSet {
    let set = IgnoreSet::explicit(None, patterns.to_vec());
    match apfs {
        Some(apfs) => set.for_apfs(apfs),
        None => set,
    }
}

/// Add to a walk's refusal which ignore rules `diff` goes by: the advice to
/// add a path to `.ckptignore` does not help where only the current file, and
/// not the checkpoint, has it.
pub fn name_the_rules(mut error: CheckpointError) -> CheckpointError {
    if error.code == "files/unreadable-directory" {
        error.message.push_str(
            ". Here the ignore rules that count are the ones saved with that checkpoint: a path \
             that only the current .ckptignore covers has to be readable, renamed or moved out of \
             the directory",
        );
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holding(paths: &[&str], patterns: &[&str]) -> TreeManifest {
        TreeManifest::new(
            None,
            patterns.iter().map(|p| p.to_string()).collect(),
            None,
            paths
                .iter()
                .map(|path| ManifestEntry::Link {
                    path: path.to_string(),
                    target: "t".to_string(),
                })
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn an_ignored_path_is_looked_at_only_where_the_checkpoint_holds_one() {
        let source = holding(&["a", "data/sub/held"], &["/data", "*.log"]);
        let ignored = IgnoredPaths::new(&source, &[], None, false);
        for path in ["a", "new", "data", "data/sub", "data/sub/held"] {
            assert!(ignored.looks_at(path), "{path}");
        }
        for path in ["data/other", "data/sub/x", "x.log", "DATA.log"] {
            assert!(!ignored.looks_at(path), "{path}");
        }
        assert_eq!(
            ignored.into_left_out(),
            ["data/other", "data/sub/x", "x.log", "DATA.log"]
        );
    }

    /// Where one name opens another, the held path is found under the
    /// spelling the directory has now; elsewhere it is another path.
    #[test]
    fn a_held_path_is_found_under_another_spelling_only_where_names_fold() {
        let source = holding(&["Sub/f"], &["/SUB"]);
        assert!(IgnoredPaths::new(&source, &[], None, true).looks_at("SUB"));
        assert!(IgnoredPaths::new(&source, &[], None, true).looks_at("SUB/f"));
        assert!(!IgnoredPaths::new(&source, &[], None, false).looks_at("SUB"));
        let decomposed = holding(&["Cafe\u{301}/f"], &["/Caf\u{e9}"]);
        let apfs = Some(ApfsNamePolicy::CONSERVATIVE);
        assert!(IgnoredPaths::new(&decomposed, &[], apfs, false).looks_at("caf\u{e9}/f"));
        assert!(!IgnoredPaths::new(&decomposed, &[], apfs, false).looks_at("caf\u{e9}/g"));
    }
}
