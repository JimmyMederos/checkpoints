//! What a plan does NOT look at: content the checkpoint's own ignore rules
//! cover.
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
//! The rules are the ones captured with the checkpoint, never the current
//! `.ckptignore`: what only the current one covers was not ignored then, so
//! the plan sees it and the rescue holds it before anything touches it.

use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;

use checkpoint_capture::{is_ignored, IgnoreSet};
use checkpoint_format::CheckpointError;
use checkpoint_fs::apfs::{widest_case_key, ApfsNamePolicy};

use crate::manifest::TreeManifest;

/// The traversal predicate of one observation, and what it left out.
pub struct IgnoredPaths<'a> {
    source: &'a TreeManifest,
    ignore: IgnoreSet,
    fold: bool,
    /// Every path the checkpoint holds and every directory above one. Built
    /// when the first ignored path is met.
    held: OnceCell<HashSet<String>>,
    left_out: RefCell<Vec<String>>,
}

impl<'a> IgnoredPaths<'a> {
    /// `fold`: the destination may open one name under another spelling, so a
    /// path the checkpoint holds is looked for under every such spelling.
    pub fn new(source: &'a TreeManifest, apfs: Option<ApfsNamePolicy>, fold: bool) -> Self {
        let ignore = IgnoreSet::explicit(None, source.ignore_patterns().to_vec());
        Self {
            source,
            ignore: match apfs {
                Some(apfs) => ignore.for_apfs(apfs),
                None => ignore,
            },
            fold: fold || apfs.is_some(),
            held: OnceCell::new(),
            left_out: RefCell::new(Vec::new()),
        }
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
            for entry in self.source.entries() {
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

/// Add to a walk's refusal which ignore rules a comparison with a checkpoint
/// goes by: the advice to add a path to `.ckptignore` does not help where only
/// the current file, and not the checkpoint, has it.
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
    use crate::manifest::ManifestEntry;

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
        let ignored = IgnoredPaths::new(&source, None, false);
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
        assert!(IgnoredPaths::new(&source, None, true).looks_at("SUB"));
        assert!(IgnoredPaths::new(&source, None, true).looks_at("SUB/f"));
        assert!(!IgnoredPaths::new(&source, None, false).looks_at("SUB"));
        let decomposed = holding(&["Cafe\u{301}/f"], &["/Caf\u{e9}"]);
        let apfs = Some(ApfsNamePolicy::CONSERVATIVE);
        assert!(IgnoredPaths::new(&decomposed, apfs, false).looks_at("caf\u{e9}/f"));
        assert!(!IgnoredPaths::new(&decomposed, apfs, false).looks_at("caf\u{e9}/g"));
    }
}
