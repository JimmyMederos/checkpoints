//! What a recycle asks on Windows besides what it asks everywhere (Windows
//! parity PR 9).
//!
//! - **Who uses the tree** ([`holders_check`]): `reclaim::free_to_recycle`, and
//!   not a look at the processes, of which Windows shows nobody's open files.
//! - **How new the build output is** ([`time_to_place`], H154, `times.rs`).
//! - **What would be lost, or is somebody else's** ([`refuse_losses`],
//!   [`Run::refuse_losses_now`]).
//! - **Names that Windows takes for one** ([`names_conflict`]).

use std::time::SystemTime;

use checkpoint_fs::ntfs::{fold_for_ntfs, unwritable_path_reason};
use checkpoint_fs::{HolderOptions, NtfsFacts};

use super::*;

/// FILETIME ticks (100 ns) between 1601 and 1970.
const UNIX_TICKS: i64 = 116_444_736_000_000_000;
const DIRECTORY: u32 = 0x10;
const REPARSE_POINT: u32 = 0x400;
const READ_ONLY: u32 = 0x1;

/// Nanoseconds since 1970, as every other platform's times are kept.
fn unix_ns(ticks: i64) -> i128 {
    (i128::from(ticks) - i128::from(UNIX_TICKS)) * 100
}

/// Git for Windows keeps the creation time as ctime and zero for what Windows
/// has no word for (measured against an index it wrote itself).
pub(super) fn look_of(facts: &NtfsFacts) -> Look {
    let (created, written) = (unix_ns(facts.creation_time), unix_ns(facts.last_write_time));
    let seconds = |ns: i128| ns.div_euclid(1_000_000_000) as u32;
    let rest = |ns: i128| ns.rem_euclid(1_000_000_000) as u32;
    Look {
        kind: match facts.attributes {
            a if a & REPARSE_POINT != 0 => EntryKind::Symlink,
            a if a & DIRECTORY != 0 => EntryKind::Dir,
            _ => EntryKind::File,
        },
        size: facts.size,
        mode: None,
        id: (
            Some(facts.file_id),
            written,
            Some(unix_ns(facts.change_time)),
        ),
        links: u64::from(facts.links),
        stamp: None,
        stat: index::EntryStat {
            ctime_s: seconds(created),
            ctime_ns: rest(created),
            mtime_s: seconds(written),
            mtime_ns: rest(written),
            size: facts.size as u32,
            ..index::EntryStat::default()
        },
    }
}

/// Is a read-only file at `rel`? Windows renames nothing over one, and flushes
/// none to the disk.
pub(super) fn is_read_only(dir: &PlatformRootedDir, rel: &str) -> Result<bool, CheckpointError> {
    let facts = dir.ntfs_facts(rel)?;
    Ok(facts.is_some_and(|facts| facts.attributes & (READ_ONLY | DIRECTORY) == READ_ONLY))
}

/// Remove a read-only file at `rel`, where ckpt writes its own now. The attribute
/// is not cleared: another name of the file has the same. (Without the file a
/// later run goes on just as well.)
pub(super) fn give_way(tree: &PlatformRootedDir, rel: &str) -> Result<(), CheckpointError> {
    if is_read_only(tree, rel)? {
        remove_own(tree, rel, false)?;
    }
    Ok(())
}

/// Refuse a tree that a program uses, or of which that cannot be told.
/// `whole`: with the look at every file, for the programs that use one without
/// a handle. `name_them`: take the time to find out who it is.
pub(super) fn holders_check(
    tree: &Path,
    whole: bool,
    name_them: bool,
) -> Result<(), CheckpointError> {
    match crate::reclaim::free_to_recycle(tree, whole, name_them) {
        None => Ok(()),
        Some(blocker) => Err(in_use_error(&blocker)),
    }
}

/// A reclaim's blocker in a recycle's words.
pub(super) fn in_use_error(blocker: &Blocker) -> CheckpointError {
    if blocker.code != "ws/in-use" {
        return refusal(blocker.code, blocker.message.clone(), JsonObject::new());
    }
    let pid = blocker
        .in_use
        .as_ref()
        .and_then(|in_use| in_use.holders.first())
        .map_or(JsonValue::Null, |holder| {
            JsonValue::Int(i64::from(holder.pid))
        });
    refusal(
        "ws/recycle-in-use",
        format!(
            "{}. A tree in use is never recycled",
            blocker.message.trim_end_matches('.')
        ),
        JsonObject::from([("pid", pid)]),
    )
}

/// `ws new` makes a folder that only the user and the system can use. A recycled
/// one is as its last owner left it, who may have let others in on purpose: that
/// is told, and neither refused nor taken back.
pub(super) fn access_note(tree: &Path) -> Option<String> {
    let crate::create::Access::Changed(why) = crate::create::access(tree) else {
        return None;
    };
    Some(format!(
        "{} is not private to you ({why}): a recycle leaves that as it was. The files it wrote \
         are private to you and the system, whoever can use the others",
        tree.display()
    ))
}

/// The time for what is placed in the tree at `path`, whose `roots` are carried
/// forward: later than the newest thing in those, and not before now. Output
/// that says it was written in the future is refused when `refuse_future`:
/// nothing could be placed that a build tool takes for newer, but with a time
/// that is not true either.
pub(super) fn time_to_place(
    path: &Path,
    roots: &[String],
    refuse_future: bool,
) -> Result<PlacingTime, CheckpointError> {
    let tree = PlatformRootedDir::open(path)?;
    let found = tree.newest_write(roots, HolderOptions::default().workers);
    if let Some((entry, error)) = found.unread.sample.first() {
        return Err(fail(
            "ws/cannot-tell",
            format!(
                "{} entries of the build output in {} could not be looked at, so it cannot be \
                 told how new it is ({entry}: {})",
                found.unread.entries,
                path.display(),
                error.message
            ),
        ));
    }
    let now = SystemTime::now();
    if let Some((newest, entry)) = found.newest.as_ref().filter(|_| refuse_future) {
        if *newest > now + AHEAD {
            return Err(fail(
                "ws/recycle-future-times",
                format!(
                    "{entry} in {} says it was written in the future (the clock was set back, or \
                     a program set the time): a build tool would take the new commit's files \
                     for older than it and not build them",
                    path.display()
                ),
            ));
        }
    }
    // A whole millisecond: some build tools compare no finer.
    let after = found.newest.map_or(SystemTime::UNIX_EPOCH, |(newest, _)| {
        newest + std::time::Duration::from_millis(1)
    });
    Ok(PlacingTime {
        after,
        at: after.max(now),
    })
}

/// What a plan refuses because a recycle could not keep it, or may not touch
/// it: a named stream of an entry that is not build output, which no rescue
/// holds, and such an entry that another account owns.
pub(super) fn refuse_losses(
    path: &Path,
    policy: &ResolvedPolicy,
    store: &Path,
    streams: Option<&crate::reclaim::NamedStreams>,
) -> Result<(), CheckpointError> {
    if let Some((entry, names, entries)) = streams.and_then(|streams| streams.in_data.as_ref()) {
        return Err(streams_error(path, entry, names, *entries));
    }
    let tree = PlatformRootedDir::open(path)?;
    let policy = Policy {
        ignore: policy.ignore.clone(),
        boundary: Boundary::new(path).with_store_root(store),
    };
    let walked = observe_files(&tree, &policy)?;
    if let Some(first) = walked.cannot_tell.first() {
        return Err(fail(
            "ws/cannot-tell",
            format!(
                "{} in {} could not be looked at ({}), so it cannot be told whether it is yours",
                first.path,
                path.display(),
                first.code
            ),
        ));
    }
    let folders = folders_of(&tree, &walked, &policy.ignore)?;
    let files = walked.entries.iter().map(|entry| entry.path.as_str());
    let folders = folders.iter().map(String::as_str);
    for entry in std::iter::once("").chain(files).chain(folders) {
        refuse_foreign(&tree, path, entry)?;
    }
    Ok(())
}

/// The folders of `tree` that are no build output and not Git's, empty ones too:
/// a walk tells of files only, and a recycle removes the folders that it has
/// emptied.
fn folders_of(
    tree: &PlatformRootedDir,
    walked: &Walked,
    ignore: &checkpoint_capture::IgnoreSet,
) -> Result<Vec<String>, CheckpointError> {
    let mut passed: HashSet<&str> = walked.protected.iter().map(String::as_str).collect();
    passed.extend(walked.ignored_roots.iter().map(|root| root.path.as_str()));
    let is_passed = |rel: &str, name: &str| {
        passed.contains(rel)
            || crate::observe::is_metadata_name(name)
            || checkpoint_capture::ignore::is_ignored(rel, ignore)
    };
    let cannot = |at: &str, err: CheckpointError| {
        let what = format!("the folder {at:?} could not be looked at: {}", err.message);
        fail("ws/cannot-tell", what)
    };
    let mut found = Vec::new();
    let mut todo: Vec<(String, PlatformRootedDir)> = vec![(String::new(), tree.try_clone()?)];
    while let Some((at, dir)) = todo.pop() {
        for entry in dir.root_entries().map_err(|err| cannot(&at, err))? {
            let name = entry.name.to_string_lossy();
            let rel = match at.as_str() {
                "" => name.to_string(),
                at => format!("{at}/{name}"),
            };
            if entry.kind != EntryKind::Dir || is_passed(&rel, &name) {
                continue;
            }
            let child = dir.look_into(&entry.name);
            if let Some(child) = child.map_err(|err| cannot(&rel, err))? {
                todo.push((rel.clone(), child));
                found.push(rel);
            }
        }
    }
    Ok(found)
}

/// Refuse `entry` of the tree at `path` if another account owns it.
fn refuse_foreign(
    tree: &PlatformRootedDir,
    path: &Path,
    entry: &str,
) -> Result<(), CheckpointError> {
    let shown = if entry.is_empty() { "." } else { entry };
    let cannot = |what: String| fail("ws/cannot-tell", what);
    let owner = tree
        .owner_sid(entry)
        .map_err(|err| cannot(format!("whose {shown} is cannot be told: {}", err.message)))?;
    let Some(owner) = owner else {
        return Ok(());
    };
    let mine = checkpoint_fs::windows_owner_is_mine(&owner).map_err(|err| {
        cannot(format!(
            "whether {shown} ({owner}) is yours cannot be told: {err}"
        ))
    })?;
    if mine {
        return Ok(());
    }
    Err(fail(
        "ws/recycle-foreign-owner",
        format!(
            "{shown} in {} belongs to another account ({owner}): what somebody else put there is \
             not removed, nor handed on to the next workspace",
            path.display()
        ),
    ))
}

fn streams_error(tree: &Path, entry: &str, names: &[String], entries: u64) -> CheckpointError {
    let more = match entries {
        0 | 1 => String::new(),
        n => format!(" (and {} more entries have some)", n - 1),
    };
    refusal(
        "ws/recycle-streams",
        format!(
            "{entry} in {} has a named stream ({}){more}, which no checkpoint holds, so a recycle \
             would lose it. Remove the stream, or reclaim the workspace by its name, which says \
             what goes",
            tree.display(),
            names.join(", ")
        ),
        JsonObject::from([("path", JsonValue::from(entry))]),
    )
}

/// Two names of the new commit that Windows takes for one, one that it cannot
/// write, or a carried folder that the commit spells another way. Git writes
/// what it can of such a commit; a recycle does not begin.
pub(super) fn names_conflict(roots: &[String], tree: &GitTree) -> Option<String> {
    let mut seen: HashMap<String, &str> = HashMap::new();
    let paths = tree.rows.iter().map(|row| row.path.as_str());
    for path in paths.chain(tree.gitlinks.iter().map(String::as_str)) {
        if let Some(why) = unwritable_path_reason(path) {
            return Some(format!(
                "the new commit tracks {path}, which Windows cannot write ({why})"
            ));
        }
        let mut at = path;
        loop {
            match seen.insert(fold_for_ntfs(at), at) {
                Some(other) if other != at => {
                    return Some(format!(
                        "the new commit tracks {other} and {at}, which are one name on Windows"
                    ))
                }
                // The folders above it are in already.
                Some(_) => break,
                None => {}
            }
            match at.rsplit_once('/') {
                Some((up, _)) => at = up,
                None => break,
            }
        }
    }
    for root in roots {
        let mut at = root.as_str();
        while let Some((up, _)) = at.rsplit_once('/') {
            if let Some(other) = seen.get(&fold_for_ntfs(up)).filter(|other| **other != up) {
                return Some(format!(
                    "the new commit has the folder {other}, which the tree has as {up} with the \
                     rebuildable {root} in it"
                ));
            }
            at = up;
        }
    }
    None
}

impl Run<'_> {
    /// The folders that are carried forward: those the proof saw, or, where this
    /// run proved nothing, those that are there.
    fn carried(&self) -> Result<Vec<String>, CheckpointError> {
        let roots = |walked: &Walked| {
            let roots = walked.ignored_roots.iter();
            roots.map(|root| root.path.clone()).collect::<Vec<_>>()
        };
        if let Some(proof) = &self.proof {
            return Ok(roots(&proof.walked));
        }
        let policy = Policy {
            ignore: self.policy.ignore.clone(),
            boundary: Boundary::new(&self.tree_path).with_store_root(&self.store),
        };
        Ok(roots(&observe_files(&self.open_tree()?, &policy)?))
    }

    /// See [`time_to_place`]. Output from the future is refused only while
    /// nothing was removed yet.
    pub(super) fn time_to_place(&self) -> Result<PlacingTime, CheckpointError> {
        let untouched = self.info().phase == RECYCLE_INTENT;
        time_to_place(&self.tree_path, &self.carried()?, untouched)
    }

    /// Nothing that the clearing removes, an empty folder included, is another
    /// account's or has a named stream now. The plan has asked the whole tree;
    /// this is what came since, also while a recycle was stopped.
    pub(super) fn refuse_losses_now(&self, diff: &Diff) -> Result<(), CheckpointError> {
        let tree = self.open_tree()?;
        let walked = &self.proof.as_ref().expect("proven before").walked;
        let folders = folders_of(&tree, walked, &self.policy.ignore)?;
        let folders = folders.iter().filter(|dir| !diff.keep_dirs.contains(*dir));
        for path in diff.remove.iter().chain(folders) {
            refuse_foreign(&tree, &self.tree_path, path)?;
            match tree.unsaved_streams(path)? {
                Some(names) if !names.is_empty() => {
                    return Err(streams_error(&self.tree_path, path, &names, 1))
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(paths: &[&str]) -> GitTree {
        let oid = Oid([1; 20]);
        GitTree {
            commit: oid,
            tree: oid,
            rows: paths
                .iter()
                .map(|path| import::Row {
                    mode: 0o100644,
                    oid,
                    path: path.to_string(),
                })
                .collect(),
            gitlinks: Vec::new(),
            gitlink_oids: Vec::new(),
            attributes: Vec::new(),
        }
    }

    #[test]
    fn names_that_windows_takes_for_one_are_found_before_anything_changes() {
        let roots = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let says =
            |paths: &[&str], carried: &[&str]| names_conflict(&roots(carried), &commit(paths));
        assert_eq!(
            says(&["a", "src/a", "src/b/c", "srcs"], &["src/target"]),
            None
        );
        assert!(says(&["README", "Readme"], &[]).is_some());
        assert!(says(&["src/a", "Src/b"], &[]).is_some());
        assert!(says(&["a/x", "A"], &[]).is_some());
        assert!(says(&["a/nul.txt"], &[]).unwrap().contains("cannot write"));
        assert!(says(&["a/b."], &[]).is_some());
        // The tree's `Src` would stay, with `target` in it, and take the files.
        assert!(says(&["src/a"], &["Src/target"]).unwrap().contains("Src"));
        assert_eq!(says(&["other/a"], &["Src/target"]), None);
    }

    #[test]
    fn times_are_kept_as_git_keeps_them() {
        assert_eq!(unix_ns(UNIX_TICKS), 0);
        assert_eq!(unix_ns(UNIX_TICKS + 15_000_001), 1_500_000_100);
        // Before 1970: whole seconds down, the rest up.
        let facts = |ticks| NtfsFacts {
            volume: 1,
            file_id: 2,
            creation_time: ticks,
            last_access_time: 0,
            last_write_time: ticks,
            change_time: 0,
            attributes: 0,
            size: (5 << 32) + 7,
            links: 1,
            directory: false,
            usn: None,
            journal: None,
        };
        let stat = look_of(&facts(UNIX_TICKS - 1)).stat;
        assert_eq!((stat.mtime_s, stat.mtime_ns), (u32::MAX, 999_999_900));
        // The low half of the size, and nothing where Windows has no word.
        assert_eq!((stat.size, stat.ino, stat.dev, stat.uid), (7, 0, 0, 0));
    }
}
