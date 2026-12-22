//! "Is the project data already in the store's current head?"
//!
//! The question a reclaim has to answer before it may delete anything, asked
//! here read-only. The answer is one of five states, and only the first two
//! are about the tree:
//!
//! - `saved`: every project-data path matches the head's files manifest and
//!   the head holds nothing the tree has lost;
//! - `unsaved`: some do not, with how many and a few examples;
//! - `no_store` / `no_head`: there is nothing to compare with;
//! - `cannot_tell`: the store, the head or a file could not be read.
//!
//! "Project data" here is exactly what `ckpt save` would capture (the same
//! walk under the same `.ckptignore`), so a manifest path that is ignored or
//! protected today is simply not part of the question.
//!
//! Cost: the walk already holds each file's size. A file whose size or mode
//! differs from the manifest is changed without reading it. Only same-size
//! files are read and hashed on every comparison
//! ([`checkpoint_capture::hash_files_cached`]); matching stat metadata cannot
//! prove unchanged bytes. When requested, the derived cache file is the one
//! write this module can cause, and diff writes the same non-authoritative
//! hints. Ordinary workspace status omits that bookkeeping; the public comparison
//! API and named-head/fixed-policy status calls retain it.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use checkpoint_capture::{
    cache_file_for, hash_files_cached_stamped, root_identity, StatCacheOptions, StatStamp,
    WalkEntryKind, WalkedEntry,
};
use checkpoint_format::config::STORE_FILE;
use checkpoint_format::{JsonValue, RecordId};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, MODE_MASK};
use checkpoint_history::error::Error as HistoryError;
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::{StoreFs, StoreReader};
use checkpoint_reconcile::manifest::{ManifestEntry, TreeManifest};

use crate::classify::{CannotTell, PathVerdict, Policy};

/// How many example paths an `unsaved` answer carries.
pub const SAMPLE_PATHS: usize = 10;

/// The five answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Saved {
    NoStore,
    NoHead,
    Saved {
        /// The head's name, when it was resolved through one.
        head: Option<String>,
        checkpoint: String,
    },
    Unsaved(Unsaved),
    CannotTell {
        reason: String,
    },
}

/// What differs between the tree and the head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsaved {
    pub head: Option<String>,
    pub checkpoint: String,
    /// In the tree, not in the head.
    pub added: u64,
    /// In both, with different content, kind or mode.
    pub modified: u64,
    /// In the head, no longer in the tree.
    pub removed: u64,
    /// The first few differing paths, sorted.
    pub sample: Vec<String>,
}

impl Unsaved {
    pub fn paths(&self) -> u64 {
        self.added + self.modified + self.removed
    }
}

/// How one path differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Removed,
}

/// The result of comparing a tree with a manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    /// Differing paths, sorted.
    pub changes: Vec<(String, ChangeKind)>,
    /// Files whose content could not be read to compare.
    pub unreadable: Vec<CannotTell>,
}

/// One hash result: the digest, `None` if the file vanished, or an error code.
pub type HashOutcome = Result<Option<String>, String>;

/// Compare the walked tree with a files manifest. Pure: `hasher` turns a
/// list of root-relative paths into their digests (the caller decides how,
/// and whether a cache is involved).
pub fn compare(
    entries: &[WalkedEntry],
    manifest: &TreeManifest,
    policy: &Policy,
    hasher: &mut dyn FnMut(&[String]) -> Vec<HashOutcome>,
) -> Comparison {
    let index: HashMap<&str, &ManifestEntry> = manifest
        .entries()
        .iter()
        .map(|entry| (entry.path(), entry))
        .collect();
    let mut changes: Vec<(String, ChangeKind)> = Vec::new();
    let mut to_hash: Vec<String> = Vec::new();
    let mut expected: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::with_capacity(entries.len());

    for entry in entries {
        seen.insert(entry.path.as_str());
        let path = entry.path.as_str();
        let Some(recorded) = index.get(path) else {
            changes.push((entry.path.clone(), ChangeKind::Added));
            continue;
        };
        match (&entry.kind, recorded) {
            (
                WalkEntryKind::File { size, mode },
                ManifestEntry::File {
                    hash,
                    size: recorded_size,
                    mode: recorded_mode,
                    ..
                },
            ) => {
                let size_differs = recorded_size.is_some_and(|recorded| recorded != *size);
                let mode_differs = matches!(
                    (mode, recorded_mode),
                    (Some(now), Some(then)) if *now != (*then & MODE_MASK)
                );
                match hash {
                    // No digest recorded is no claim: fail closed to changed.
                    Some(hash) if !size_differs && !mode_differs => {
                        to_hash.push(entry.path.clone());
                        expected.push(hash.as_str());
                    }
                    _ => changes.push((entry.path.clone(), ChangeKind::Modified)),
                }
            }
            (
                WalkEntryKind::Link { target },
                ManifestEntry::Link {
                    target: recorded_target,
                    ..
                },
            ) => {
                if target != recorded_target {
                    changes.push((entry.path.clone(), ChangeKind::Modified));
                }
            }
            // A file where a link was, or the reverse.
            _ => changes.push((entry.path.clone(), ChangeKind::Modified)),
        }
    }

    let mut unreadable = Vec::new();
    if !to_hash.is_empty() {
        let outcomes = hasher(&to_hash);
        for ((path, want), outcome) in to_hash.into_iter().zip(expected).zip(outcomes) {
            match outcome {
                Ok(Some(hex)) if hex == want => {}
                Ok(Some(_)) => changes.push((path, ChangeKind::Modified)),
                // It was listed a moment ago and is gone now: the tree moved
                // under the look, so this path cannot be told.
                Ok(None) => unreadable.push(CannotTell {
                    path,
                    code: "ENOENT".to_string(),
                }),
                Err(code) => unreadable.push(CannotTell { path, code }),
            }
        }
    }

    // What the head holds and the tree no longer has. Paths the policy no
    // longer treats as project data are not part of the question.
    for recorded in manifest.entries() {
        let path = recorded.path();
        if !seen.contains(path) && policy.verdict(path) == PathVerdict::Data {
            changes.push((path.to_string(), ChangeKind::Removed));
        }
    }

    changes.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(&a.0, &b.0));
    unreadable.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(&a.path, &b.path));
    Comparison {
        changes,
        unreadable,
    }
}

fn why(context: &str, code: &str) -> Saved {
    Saved::CannotTell {
        reason: format!("{context} ({code})"),
    }
}

/// The store's current head, read and ready to compare with, or the answer
/// that needs no comparison (`no_store`, `no_head`, `cannot_tell`).
pub enum Loaded {
    Ready(Box<Head>),
    Answer(Saved),
}

/// The head's name, its checkpoint and its parsed files manifest.
pub struct Head {
    name: Option<String>,
    checkpoint: String,
    manifest: TreeManifest,
}

impl Head {
    /// The head's checkpoint and its files manifest.
    pub(crate) fn checkpoint_manifest(&self) -> (&str, &TreeManifest) {
        (&self.checkpoint, &self.manifest)
    }

    /// The root identity the head's checkpoint was captured from.
    #[cfg(windows)]
    pub(crate) fn root_id(&self) -> Option<&str> {
        self.manifest.root_id()
    }
}

/// Read the store's current head and its files manifest. This does not
/// depend on the tree, so a caller can do it while the tree is being walked.
pub fn load_head(store_root: &Path) -> Loaded {
    load_head_named(store_root, None)
}

/// [`load_head`] for a named head (a workspace's own save line) instead of
/// the store's current one. A head that does not exist is `no_head`.
pub fn load_head_named(store_root: &Path, name: Option<&str>) -> Loaded {
    let (reader, head) = match resolve_head(store_root, name) {
        Ok(found) => found,
        Err(answer) => return Loaded::Answer(answer),
    };
    match load_manifest(&reader, &head.id) {
        Ok(manifest) => Loaded::Ready(Box::new(Head {
            name: head.head,
            checkpoint: head.id,
            manifest,
        })),
        Err(reason) => Loaded::Answer(Saved::CannotTell { reason }),
    }
}

/// The store's head `name` (or current head), resolved to its checkpoint, or
/// the answer that needs no comparison.
fn resolve_head(
    store_root: &Path,
    name: Option<&str>,
) -> Result<(StoreReader, checkpoint_history::Resolution), Saved> {
    match StoreFs::open(store_root).read_file(STORE_FILE, ByteBudget::STORE_CONFIG) {
        Ok(Some(_)) => {}
        Ok(None) => return Err(Saved::NoStore),
        Err(err) => {
            return Err(why("the store config could not be read", err.code));
        }
    }
    let reader = StoreReader::new(store_root);
    if let Some(name) = name {
        match reader.heads.exists(name) {
            Ok(true) => {}
            Ok(false) => return Err(Saved::NoHead),
            Err(err) => {
                return Err(why(
                    "the workspace head could not be looked up",
                    &err.code_string(),
                ));
            }
        }
    }
    match reader.resolve(name) {
        Ok(head) => Ok((reader, head)),
        Err(HistoryError::Checkpoint(err)) if err.code == "store/empty" => Err(Saved::NoHead),
        Err(err) => Err(why(
            "the current head could not be resolved",
            &err.code_string(),
        )),
    }
}

/// Was the checkpoint of a head of the store captured from the root that `is_it`
/// knows by its identity? The current head is asked first, and then all that are
/// no workspace's: a workspace's can be the current one, after a load of it.
pub(crate) fn has_head_from(store_root: &Path, is_it: impl Fn(&str) -> bool) -> bool {
    let is_from_it = |name| matches!(head_root_id(store_root, name), Ok(Some(id)) if is_it(&id));
    if is_from_it(None) {
        return true;
    }
    let heads = StoreReader::new(store_root).heads.list();
    let heads = heads.unwrap_or_default();
    let mut heads = heads.iter().filter_map(JsonValue::as_object);
    heads.any(|head| {
        let text = |key| head.get(key).and_then(JsonValue::as_str);
        text("workspace").is_none() && text("name").is_some_and(|name| is_from_it(Some(name)))
    })
}

/// The root identity the checkpoint of the store's head `name`, or its current
/// one, was captured from (its manifest's `root_id`). The head is resolved every time; the
/// identity is read from its manifest once per checkpoint in a process (a
/// checkpoint never changes), not on every policy lookup: a large tree's
/// manifest is tens of megabytes.
pub(crate) fn head_root_id(store_root: &Path, name: Option<&str>) -> Result<Option<String>, Saved> {
    use std::sync::{Mutex, OnceLock};
    type Known = HashMap<(std::path::PathBuf, String), Option<String>>;
    static KNOWN: OnceLock<Mutex<Known>> = OnceLock::new();
    let (reader, head) = resolve_head(store_root, name)?;
    let key = (store_root.to_path_buf(), head.id.clone());
    let known = KNOWN.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(found) = known.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return Ok(found.clone());
    }
    let manifest =
        load_manifest(&reader, &head.id).map_err(|reason| Saved::CannotTell { reason })?;
    let root_id = manifest.root_id().map(str::to_string);
    known
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, root_id.clone());
    Ok(root_id)
}

/// Say whether `entries` (the project data under `root`) is already
/// captured by the head [`load_head`] read.
///
/// `unreadable_paths` is how many paths the walk could not read: a
/// comparison against a tree that was not fully seen would call the unseen
/// part "removed", so with any unreadable path the answer is `cannot_tell`
/// (after the store and head have been established, so `no_store` and
/// `no_head` stay truthful).
///
/// The second value lists files whose content could not be read; the caller
/// moves them to the cannot-tell class.
/// Retains historical stat-cache bookkeeping for existing comparison callers.
pub fn check(
    loaded: Loaded,
    store_root: &Path,
    root: &Path,
    rooted: &PlatformRootedDir,
    entries: &[WalkedEntry],
    policy: &Policy,
    unreadable_paths: usize,
) -> (Saved, Vec<CannotTell>) {
    check_with_stat_cache(
        loaded,
        Some(store_root),
        root,
        rooted,
        entries,
        policy,
        unreadable_paths,
    )
}

pub(crate) fn check_with_stat_cache(
    loaded: Loaded,
    store_root: Option<&Path>,
    root: &Path,
    rooted: &PlatformRootedDir,
    entries: &[WalkedEntry],
    policy: &Policy,
    unreadable_paths: usize,
) -> (Saved, Vec<CannotTell>) {
    let head = match loaded {
        Loaded::Ready(head) => *head,
        Loaded::Answer(saved) => return (saved, Vec::new()),
    };
    if unreadable_paths > 0 {
        return (
            Saved::CannotTell {
                reason: format!(
                    "{unreadable_paths} path(s) could not be read, so the tree was not fully seen"
                ),
            },
            Vec::new(),
        );
    }

    let root_id = root_identity(root);
    let cache =
        store_root.map(|store_root| StatCacheOptions::new(cache_file_for(store_root, &root_id)));
    let mut hasher = |paths: &[String]| -> Vec<HashOutcome> {
        // The walk's stats are cache metadata hints only; the comparison
        // still reads and hashes each file's current content.
        let stamps = stamps_for(entries, paths);
        hash_files_cached_stamped(
            root,
            rooted,
            paths,
            Some(&stamps),
            ByteBudget::FILES_CONTENT,
            &root_id,
            cache.as_ref(),
        )
        .into_iter()
        .map(|outcome| outcome.map_err(|err| err.code.to_string()))
        .collect()
    };
    let comparison = compare(entries, &head.manifest, policy, &mut hasher);
    if !comparison.unreadable.is_empty() {
        return (
            Saved::CannotTell {
                reason: format!(
                    "{} file(s) could not be read to compare with the head",
                    comparison.unreadable.len()
                ),
            },
            comparison.unreadable,
        );
    }
    let saved = if comparison.changes.is_empty() {
        Saved::Saved {
            head: head.name,
            checkpoint: head.checkpoint,
        }
    } else {
        let count = |kind| comparison.changes.iter().filter(|c| c.1 == kind).count() as u64;
        Saved::Unsaved(Unsaved {
            head: head.name,
            checkpoint: head.checkpoint,
            added: count(ChangeKind::Added),
            modified: count(ChangeKind::Modified),
            removed: count(ChangeKind::Removed),
            sample: comparison
                .changes
                .iter()
                .take(SAMPLE_PATHS)
                .map(|(path, _)| path.clone())
                .collect(),
        })
    };
    (saved, Vec::new())
}

/// The walk's stat tuples for `paths`, which `compare` takes from `entries`
/// in order (so one forward pass finds each). A path not found simply gets
/// no stamp and is probed by path.
fn stamps_for(entries: &[WalkedEntry], paths: &[String]) -> Vec<Option<StatStamp>> {
    let mut remaining = entries.iter();
    paths
        .iter()
        .map(|path| {
            // real-path: tree-relative paths, spelled by the same walk.
            remaining
                .by_ref()
                .find(|entry| entry.path == *path)
                .and_then(|entry| entry.stamp)
        })
        .collect()
}

/// The files lane payload of one checkpoint, or why it cannot be read.
fn load_payload(
    reader: &StoreReader,
    checkpoint: &str,
) -> Result<checkpoint_format::JsonValue, String> {
    let id = RecordId::new(checkpoint.to_string())
        .map_err(|err| format!("the head names a malformed checkpoint ({})", err.code))?;
    let record = reader.records.read(&id).map_err(|err| {
        format!(
            "the head's checkpoint could not be read ({})",
            err.code_string()
        )
    })?;
    match read_manifest(&reader.blobs, &reader.registry, &record, FILES_LANE) {
        Ok(payload) => Ok(payload),
        Err(HistoryError::Checkpoint(err)) if err.code == "lane/absent" => {
            Err("the head's checkpoint carries no files lane".to_string())
        }
        Err(err) => Err(format!(
            "the head's files manifest could not be read ({})",
            err.code_string()
        )),
    }
}

/// The files manifest of one checkpoint, or why it cannot be read.
pub(crate) fn load_manifest(
    reader: &StoreReader,
    checkpoint: &str,
) -> Result<TreeManifest, String> {
    let payload = load_payload(reader, checkpoint)?;
    TreeManifest::from_payload(&payload)
        .map_err(|err| format!("the head's files manifest is malformed ({})", err.code))
}

/// A digest of an ignore set's patterns: what a reclaim records when it
/// begins and checks again before a resumed delete.
pub(crate) fn ignore_digest(set: &checkpoint_capture::IgnoreSet) -> String {
    let mut text = String::new();
    for pattern in set.patterns() {
        text.push_str(pattern);
        text.push('\n');
    }
    checkpoint_format::sha256_hex(text.as_bytes())
}

/// The ignore set a checkpoint was CAPTURED under (its payload records the
/// effective patterns, inherited or not). A reclaim whose delete is under way
/// has already removed the tree's own `.ckptignore` along with the rest of
/// the project data, so the policy it must keep judging by is the one the
/// rescue was made under, read back from the rescue itself.
pub(crate) fn load_ignore(
    reader: &StoreReader,
    checkpoint: &str,
) -> Result<checkpoint_capture::IgnoreSet, String> {
    let payload = load_payload(reader, checkpoint)?;
    let ignore = payload
        .as_object()
        .and_then(|o| o.get("ignore"))
        .and_then(|v| v.as_object())
        .ok_or_else(|| "the rescue records no ignore policy".to_string())?;
    let patterns = ignore
        .get("patterns")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "the rescue's ignore policy has no patterns".to_string())?
        .iter()
        .map(|p| p.as_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()
        .ok_or_else(|| "the rescue's ignore policy is malformed".to_string())?;
    let source = ignore
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Ok(checkpoint_capture::IgnoreSet::explicit(source, patterns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_capture::{Boundary, IgnoreSet};

    fn policy(patterns: &[&str]) -> Policy {
        Policy {
            ignore: IgnoreSet::explicit(
                Some(".ckptignore".into()),
                patterns.iter().map(|p| p.to_string()).collect(),
            ),
            boundary: Boundary::new("/proj"),
        }
    }

    fn file(path: &str, size: u64) -> WalkedEntry {
        WalkedEntry {
            path: path.into(),
            kind: WalkEntryKind::File { size, mode: None },
            stamp: None,
        }
    }

    fn recorded(path: &str, size: u64, hash: &str) -> ManifestEntry {
        ManifestEntry::File {
            path: path.into(),
            hash: Some(hash.into()),
            size: Some(size),
            mode: None,
        }
    }

    fn manifest(entries: Vec<ManifestEntry>) -> TreeManifest {
        TreeManifest::new(None, Vec::new(), None, entries).unwrap()
    }

    /// A hasher over a fixed table; records what it was asked to read.
    fn table<'a>(
        digests: &[(&str, &str)],
        asked: &'a std::cell::RefCell<Vec<String>>,
    ) -> impl FnMut(&[String]) -> Vec<HashOutcome> + 'a {
        let digests: HashMap<String, String> = digests
            .iter()
            .map(|(p, h)| (p.to_string(), h.to_string()))
            .collect();
        move |paths: &[String]| {
            asked.borrow_mut().extend(paths.iter().cloned());
            paths
                .iter()
                .map(|p| match digests.get(p) {
                    Some(hex) if hex == "ENOENT" => Ok(None),
                    Some(hex) if hex.starts_with("E") => Err(hex.clone()),
                    Some(hex) => Ok(Some(hex.clone())),
                    None => Err("EIO".to_string()),
                })
                .collect()
        }
    }

    #[test]
    fn an_unchanged_tree_is_saved_and_only_same_size_files_are_hashed() {
        let manifest = manifest(vec![
            recorded("a.txt", 3, "aa"),
            recorded("big.bin", 100, "bb"),
        ]);
        // big.bin grew: changed without reading it. a.txt matches by hash.
        let entries = [file("a.txt", 3), file("big.bin", 101)];
        let asked = Default::default();
        let out = compare(
            &entries,
            &manifest,
            &policy(&[]),
            &mut table(&[("a.txt", "aa")], &asked),
        );
        assert_eq!(out.changes, [("big.bin".to_string(), ChangeKind::Modified)]);
        assert_eq!(*asked.borrow(), ["a.txt"]);

        let same = [file("a.txt", 3), file("big.bin", 100)];
        let out = compare(
            &same,
            &manifest,
            &policy(&[]),
            &mut table(&[("a.txt", "aa"), ("big.bin", "bb")], &asked),
        );
        assert!(out.changes.is_empty() && out.unreadable.is_empty());
    }

    #[test]
    fn added_modified_and_removed_paths_are_each_named() {
        let manifest = manifest(vec![
            recorded("keep.txt", 1, "k"),
            recorded("edit.txt", 1, "old"),
            recorded("gone.txt", 1, "g"),
        ]);
        let entries = [file("keep.txt", 1), file("edit.txt", 1), file("new.txt", 5)];
        let asked = Default::default();
        let out = compare(
            &entries,
            &manifest,
            &policy(&[]),
            &mut table(&[("keep.txt", "k"), ("edit.txt", "new")], &asked),
        );
        assert_eq!(
            out.changes,
            [
                ("edit.txt".to_string(), ChangeKind::Modified),
                ("gone.txt".to_string(), ChangeKind::Removed),
                ("new.txt".to_string(), ChangeKind::Added),
            ]
        );
    }

    #[test]
    fn a_head_path_the_policy_no_longer_saves_is_not_a_removal() {
        let manifest = manifest(vec![
            recorded("src/a.rs", 1, "a"),
            recorded("target/debug/app", 9, "t"),
            recorded(".jj/store", 9, "j"),
        ]);
        let entries = [file("src/a.rs", 1)];
        let asked = Default::default();
        let out = compare(
            &entries,
            &manifest,
            &policy(&["target/"]),
            &mut table(&[("src/a.rs", "a")], &asked),
        );
        assert!(out.changes.is_empty());
    }

    #[test]
    fn a_missing_digest_in_the_head_fails_closed_to_modified() {
        let manifest = manifest(vec![ManifestEntry::File {
            path: "a.txt".into(),
            hash: None,
            size: Some(1),
            mode: None,
        }]);
        let asked = Default::default();
        let out = compare(
            &[file("a.txt", 1)],
            &manifest,
            &policy(&[]),
            &mut table(&[], &asked),
        );
        assert_eq!(out.changes, [("a.txt".to_string(), ChangeKind::Modified)]);
        assert!(asked.borrow().is_empty());
    }

    #[test]
    fn links_compare_by_target_and_kind_flips_are_changes() {
        let manifest = manifest(vec![
            ManifestEntry::Link {
                path: "ln".into(),
                target: "a".into(),
            },
            ManifestEntry::Link {
                path: "same".into(),
                target: "x".into(),
            },
            recorded("was-file", 1, "f"),
        ]);
        let link = |path: &str, target: &str| WalkedEntry {
            path: path.into(),
            kind: WalkEntryKind::Link {
                target: target.into(),
            },
            stamp: None,
        };
        let entries = [link("ln", "b"), link("same", "x"), link("was-file", "t")];
        let asked = Default::default();
        let out = compare(&entries, &manifest, &policy(&[]), &mut table(&[], &asked));
        assert_eq!(
            out.changes,
            [
                ("ln".to_string(), ChangeKind::Modified),
                ("was-file".to_string(), ChangeKind::Modified),
            ]
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_is_named_not_assumed_unchanged() {
        let manifest = manifest(vec![recorded("locked", 1, "x"), recorded("gone", 1, "y")]);
        let entries = [file("locked", 1), file("gone", 1)];
        let asked = Default::default();
        let out = compare(
            &entries,
            &manifest,
            &policy(&[]),
            &mut table(&[("locked", "EACCES"), ("gone", "ENOENT")], &asked),
        );
        assert!(out.changes.is_empty());
        assert_eq!(
            out.unreadable,
            [
                CannotTell {
                    path: "gone".into(),
                    code: "ENOENT".into()
                },
                CannotTell {
                    path: "locked".into(),
                    code: "EACCES".into()
                },
            ]
        );
    }

    #[test]
    fn a_mode_change_is_a_change_where_modes_are_observable() {
        let manifest = manifest(vec![ManifestEntry::File {
            path: "run.sh".into(),
            hash: Some("h".into()),
            size: Some(1),
            mode: Some(0o644),
        }]);
        let executable = WalkedEntry {
            path: "run.sh".into(),
            kind: WalkEntryKind::File {
                size: 1,
                mode: Some(0o755),
            },
            stamp: None,
        };
        let asked = Default::default();
        let out = compare(
            &[executable],
            &manifest,
            &policy(&[]),
            &mut table(&[("run.sh", "h")], &asked),
        );
        assert_eq!(out.changes, [("run.sh".to_string(), ChangeKind::Modified)]);
    }
}
