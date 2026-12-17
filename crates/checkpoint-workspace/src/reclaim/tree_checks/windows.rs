//! The Windows checks; see the parent module.

use std::path::Path;
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{
    Holder, HolderAnswer, HolderOptions, OpenCheck, PlatformRootedDir, RemovalCheck, TreeSurvey,
    Unanswered,
};

use super::super::{progress, Blocker, TRASH_DIR};
use super::{Checks, Holding, InUse, LastLook, NamedStreams, NoAnswer};

/// How long a step is tried again that another program's passing handle (a
/// virus scanner's, an indexer's) can refuse.
const PATIENCE: Duration = Duration::from_secs(2);
const PAUSE: Duration = Duration::from_millis(50);

/// A refusal another program's handle explains: a sharing violation, a file
/// that is mapped or runs, a rename with something open beneath it (all
/// `EACCES`, as is a denied access), or `fs/held-open`.
fn may_be_in_use(error: &CheckpointError) -> bool {
    matches!(error.code, "EACCES" | "EPERM" | "EBUSY") || error.code == "fs/held-open"
}

/// The program was asked to let go and did not answer: waiting for it again
/// is as vain, and takes as long.
fn never_answers(error: &CheckpointError) -> bool {
    error.detail.get("why").and_then(JsonValue::as_str) == Some("no-answer")
}

/// Do `step` again, for up to two seconds, while another program's handle may
/// be what refuses it.
pub(in crate::reclaim) fn patiently<T>(
    mut step: impl FnMut() -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    let started = Instant::now();
    loop {
        match step() {
            Err(error)
                if may_be_in_use(&error)
                    && !never_answers(&error)
                    && started.elapsed() < PATIENCE =>
            {
                std::thread::sleep(PAUSE);
            }
            answer => return answer,
        }
    }
}

/// Move the tree within `parent`, without replacing anything.
pub(in crate::reclaim) fn rename(
    parent: &PlatformRootedDir,
    from: &str,
    to: &str,
) -> Result<(), CheckpointError> {
    patiently(|| parent.rename_noreplace(from, to))
}

pub(in crate::reclaim) fn plan_checks(
    tree: &Path,
    disposable: &(dyn Fn(&str) -> bool + Sync),
) -> Checks {
    let mut checks = Checks::default();
    checks.blockers.extend(own_directory(tree));
    checks.blockers.extend(trash_blocker(tree));
    let root = match PlatformRootedDir::open(tree) {
        Ok(root) => root,
        Err(error) => {
            checks.blockers.push(unopened(tree, &error));
            return checks;
        }
    };
    let survey = survey(&root, disposable);
    let refused = survey_blockers(&survey);
    checks.streams = Some(streams_of(survey));
    // A tree the survey refuses has entries the next look cannot ask.
    if refused.is_empty() {
        checks.blockers.extend(delete_blocker(&root));
    } else {
        checks.blockers.extend(refused);
    }
    checks
}

pub(in crate::reclaim) fn still_free(tree: &Path) -> Option<Blocker> {
    if let Some(blocker) = own_directory(tree) {
        return Some(blocker);
    }
    match PlatformRootedDir::open(tree) {
        Ok(root) => delete_blocker(&root),
        Err(error) => Some(unopened(tree, &error)),
    }
}

/// Any program that uses the tree, or an entry that gave no answer. `None` is
/// the one answer that says nobody does: every entry answered one fresh look,
/// and none was in use (`HolderAnswer::Free`).
pub(in crate::reclaim) fn who_uses(tree: &Path) -> Option<Blocker> {
    if let Some(blocker) = own_directory(tree) {
        return Some(blocker);
    }
    let _step = progress::step("looking for programs that use the tree");
    let root = match PlatformRootedDir::open(tree) {
        Ok(root) => root,
        Err(error) => return Some(unopened(tree, &error)),
    };
    match root.holders(HolderOptions::default()) {
        HolderAnswer::Free => None,
        HolderAnswer::Held { by, unanswered } => Some(held(by, unanswered)),
        HolderAnswer::CannotTell(why) => Some(not_told(why)),
    }
}

/// May a recycle take the tree over (docs/HAZARDS.md W58)? `None`: no handle is
/// open on it or beneath it, and, with `whole`, no program has one of its files
/// mapped for writing, runs or has loaded one.
///
/// Less than [`who_uses`], which costs more than most recycles save: not seen
/// is a program that only READS a file, without a handle or by a hard link
/// outside the tree. It can lose nothing: a recycle never writes in a file,
/// and what it removes is saved. For a recycle alone, whose owner has said that
/// they are done with the tree; what acts unattended asks `who_uses`.
///
/// `name_them`: name the programs that are in the way, which takes the long
/// look.
pub(in crate::reclaim) fn free_to_recycle(
    tree: &Path,
    whole: bool,
    name_them: bool,
) -> Option<Blocker> {
    let found = own_directory(tree).or_else(|| open_in(tree, name_them));
    if found.is_some() || !whole {
        return found;
    }
    // The handles last: that look is as fresh as any can be.
    still_free(tree).or_else(|| open_in(tree, name_them))
}

/// Whoever has a handle open on the tree or beneath it.
fn open_in(tree: &Path, name_them: bool) -> Option<Blocker> {
    let asked = || -> Result<OpenCheck, CheckpointError> {
        let expected = PlatformRootedDir::open(tree)?.identity();
        let (Some(parent), Some(name)) = (tree.parent(), tree.file_name()) else {
            return Err(refusal(
                "ws/cannot-tell",
                "it has no folder above it",
                JsonObject::new(),
            ));
        };
        let parent = PlatformRootedDir::open(parent)?;
        parent.child_open_check(&name.to_string_lossy(), expected, PATIENCE)
    };
    match asked() {
        Ok(OpenCheck::NothingOpen) => None,
        Ok(OpenCheck::Top(by)) => Some(held(by, None)),
        Ok(OpenCheck::Beneath) => {
            let named = name_them.then(|| who_stopped_the_rename(tree)).flatten();
            Some(named.unwrap_or_else(|| {
                Blocker::verdict(
                    "ws/in-use",
                    "the tree is in use: a program has a file or a folder in it open (a terminal \
                     or an editor in one of its folders counts). Close it and run the command \
                     again. (Windows says the same of a tree that you may not rename: if nothing \
                     has it open, look at the permissions of the folder above it)",
                )
            }))
        }
        Ok(OpenCheck::CannotTell(error)) | Err(error) => Some(Blocker::cannot_tell(
            "ws/cannot-tell",
            format!(
                "whether a program uses {} could not be found out: {}",
                tree.display(),
                error.message
            ),
        )),
    }
}

pub(in crate::reclaim) fn last_look(
    tree: &Path,
    disposable: &(dyn Fn(&str) -> bool + Sync),
) -> LastLook {
    let root = match PlatformRootedDir::open(tree) {
        Ok(root) => root,
        Err(error) => {
            return LastLook {
                blocker: Some(unopened(tree, &error)),
                streams: None,
            }
        }
    };
    let survey = survey(&root, disposable);
    LastLook {
        blocker: as_one(survey_blockers(&survey)).or_else(|| delete_blocker(&root)),
        streams: Some(streams_of(survey)),
    }
}

/// One blocker that says what all of them say. A look that could not be made
/// decides its code, as everywhere: it is the less certain answer.
fn as_one(mut blockers: Vec<Blocker>) -> Option<Blocker> {
    // Stable: the others keep their order.
    blockers.sort_by_key(|blocker| !blocker.cannot_tell);
    let mut blockers = blockers.into_iter();
    let mut one = blockers.next()?;
    for other in blockers {
        one.message = format!("{}. Besides, {}", one.message, other.message);
    }
    Some(one)
}

fn streams_of(survey: TreeSurvey) -> NamedStreams {
    let kept = survey.stream_marks.len() <= checkpoint_fs::STREAM_MARKS;
    let in_data = survey.streams_in_data;
    let first = in_data.sample.into_iter().next();
    NamedStreams {
        in_data: first.map(|(path, streams)| (path, streams, in_data.entries)),
        marks: kept.then_some(survey.stream_marks),
        entries: survey.streams.entries,
        sample: survey.streams.sample,
        seen: survey.streams_seen,
    }
}

/// The rename was refused for as long as it was tried. `None`: no program
/// uses the tree, so something else refused it.
pub(in crate::reclaim) fn who_stopped_the_rename(tree: &Path) -> Option<Blocker> {
    let _step = progress::step("looking for the programs that use the tree");
    let root = match PlatformRootedDir::open(tree) {
        Ok(root) => root,
        Err(error) => return Some(unopened(tree, &error)),
    };
    // The rename has just waited; waiting again would only let a program that
    // did stop it go unnamed.
    let options = HolderOptions {
        retry: Duration::ZERO,
        ..HolderOptions::default()
    };
    match root.holders(options) {
        HolderAnswer::Free => None,
        HolderAnswer::Held { by, unanswered } => Some(held(by, unanswered)),
        HolderAnswer::CannotTell(why) => Some(not_told(why)),
    }
}

/// Who stopped a delete part way, if a program did. The cheap look first; a
/// program that only reads and has a lease, or uses a stream, is seen by the
/// other one only.
pub(in crate::reclaim) fn who_stopped_the_delete(tree: &Path) -> Option<Blocker> {
    let _step = progress::step("looking for the program that stopped the delete");
    let root = PlatformRootedDir::open(tree).ok()?;
    let options = HolderOptions {
        retry: Duration::ZERO,
        ..HolderOptions::default()
    };
    if let RemovalCheck::Blocked { by, unanswered } = root.removal_blockers(options) {
        return Some(held(by, unanswered));
    }
    match root.holders(options) {
        HolderAnswer::Held { by, unanswered } => Some(held(by, unanswered)),
        HolderAnswer::Free | HolderAnswer::CannotTell(_) => None,
    }
}

fn unopened(tree: &Path, error: &CheckpointError) -> Blocker {
    Blocker::cannot_tell(
        "ws/cannot-tell",
        format!(
            "{} could not be opened to look at what is in it: {}",
            tree.display(),
            error.message
        ),
    )
}

fn survey(root: &PlatformRootedDir, disposable: &(dyn Fn(&str) -> bool + Sync)) -> TreeSurvey {
    let _step = progress::step("looking at every file and folder of the tree");
    root.survey_for_removal(disposable, HolderOptions::default().workers)
}

fn delete_blocker(root: &PlatformRootedDir) -> Option<Blocker> {
    let _step = progress::step("looking for programs that would stop the delete");
    blocker_of(root.removal_blockers(HolderOptions::default()))
}

fn blocker_of(answer: RemovalCheck) -> Option<Blocker> {
    match answer {
        RemovalCheck::NoBlockerSeen => None,
        RemovalCheck::Blocked { by, unanswered } => Some(held(by, unanswered)),
        RemovalCheck::CannotTell(why) => Some(not_told(why)),
    }
}

fn some(entries: u64, sample: &[(String, CheckpointError)]) -> String {
    let mut shown: Vec<String> = sample
        .iter()
        .map(|(_, error)| error.message.clone())
        .collect();
    let more = entries.saturating_sub(shown.len() as u64);
    if more > 0 {
        shown.push(format!("and {more} more"));
    }
    shown.join("; ")
}

/// One blocker for each kind of refusal, and one for what could not be read.
fn survey_blockers(survey: &TreeSurvey) -> Vec<Blocker> {
    let mut blockers = Vec::new();
    let refused = &survey.refused;
    let mut codes: Vec<&'static str> = refused.sample.iter().map(|(_, e)| e.code).collect();
    codes.sort_unstable();
    codes.dedup();
    if let Some(first) = codes.first() {
        let hint = refused
            .sample
            .iter()
            .find(|(_, error)| error.code == *first)
            .and_then(|(_, error)| error.detail.get("hint"))
            .and_then(JsonValue::as_str)
            .map(|hint| format!(" ({hint})"))
            .unwrap_or_default();
        blockers.push(Blocker::verdict(
            first,
            format!(
                "{} entr{} of the tree cannot be removed safely, so none of it is: {}{hint}",
                refused.entries,
                if refused.entries == 1 { "y" } else { "ies" },
                some(refused.entries, &refused.sample),
            ),
        ));
    }
    if survey.unread.entries > 0 {
        blockers.push(Blocker::cannot_tell(
            "ws/cannot-tell",
            format!(
                "{} entr{} of the tree could not be looked at, so it cannot be shown to be safe \
                 to delete: {}",
                survey.unread.entries,
                if survey.unread.entries == 1 {
                    "y"
                } else {
                    "ies"
                },
                some(survey.unread.entries, &survey.unread.sample)
            ),
        ));
    }
    blockers
}

/// ckpt's own working directory keeps the tree from being moved, and the
/// looks at other programs leave ckpt out.
fn own_directory(tree: &Path) -> Option<Blocker> {
    let inside = std::env::current_dir().and_then(|here| {
        let here = checkpoint_fs::ntfs::real_path(&here)?;
        let tree = checkpoint_fs::ntfs::real_path(tree)?;
        Ok(checkpoint_fs::ntfs::path_within(&here, &tree))
    });
    match inside {
        Ok(false) => None,
        Ok(true) => Some(Blocker::verdict(
            "ws/in-use",
            format!(
                "this command runs in the workspace's own folder, and Windows does not move or \
                 delete the folder a program runs in: change to a folder outside {} and run it \
                 again",
                tree.display()
            ),
        )),
        Err(error) => Some(Blocker::cannot_tell(
            "ws/cannot-tell",
            format!(
                "whether this command itself runs in {} could not be found out: {error}",
                tree.display()
            ),
        )),
    }
}

fn no_answers(unanswered: Option<Unanswered>) -> (u64, Vec<NoAnswer>) {
    unanswered.map_or((0, Vec::new()), |why| {
        let sample = why.sample.into_iter().map(|(path, error)| NoAnswer {
            path,
            code: error.code.to_string(),
            message: error.message,
        });
        (why.entries, sample.collect())
    })
}

fn unanswered_text(in_use: &InUse) -> String {
    let shown: Vec<String> = in_use
        .sample
        .iter()
        .map(|entry| format!("{} ({}: {})", entry.path, entry.code, entry.message))
        .collect();
    format!(
        "{} entr{} gave no answer: {}{}",
        in_use.unanswered,
        if in_use.unanswered == 1 { "y" } else { "ies" },
        shown.join("; "),
        if in_use.unanswered > shown.len() as u64 {
            "; ..."
        } else {
            ""
        }
    )
}

/// `ws/in-use`: programs were seen.
fn held(by: Vec<Holder>, unanswered: Option<Unanswered>) -> Blocker {
    const SHOWN: usize = 5;
    let (count, sample) = no_answers(unanswered);
    let holders: Vec<Holding> = by
        .into_iter()
        .map(|holder| Holding {
            pid: holder.pid,
            command: holder.command,
            mine: holder.mine,
            how: holder.how.describe(),
            path: holder.path,
            entries: holder.entries,
        })
        .collect();
    let mut shown: Vec<String> = holders.iter().take(SHOWN).map(one).collect();
    if holders.len() > SHOWN {
        shown.push(format!("{} more", holders.len() - SHOWN));
    }
    let git_watches = holders.iter().any(|holder| {
        holder.how == "directory"
            && holder
                .command
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("git.exe"))
    });
    let in_use = InUse {
        holders,
        unanswered: count,
        sample,
    };
    let mut message =
        format!(
        "the tree is in use by {}. Close {} (a terminal or editor opened in the folder counts) \
         and run the command again",
        shown.join("; "),
        if in_use.holders.len() == 1 { "it" } else { "them" },
    );
    if git_watches {
        message.push_str(
            ". If that git.exe is git's file watcher, `git fsmonitor--daemon stop`, run in the \
             folder, ends it",
        );
    }
    if count > 0 {
        message.push_str(&format!(
            ". There may be others: {}",
            unanswered_text(&in_use)
        ));
    }
    Blocker::verdict("ws/in-use", message).with_in_use(in_use)
}

fn one(holder: &Holding) -> String {
    let name = holder.command.as_deref().unwrap_or("a program");
    let what = match (holder.how, holder.path.as_str()) {
        ("directory", ".") => "the workspace folder itself".to_string(),
        ("directory", path) => format!("the folder {path}"),
        (_, path) => path.to_string(),
    };
    let more = match holder.entries {
        0 | 1 => String::new(),
        n => format!(" and {} more", n - 1),
    };
    let whose = match (holder.pid, holder.mine) {
        // What is opened through this computer's network shares.
        (4, _) => ", Windows itself: often another computer, through a shared folder",
        (_, Some(false)) => ", another account's",
        _ => "",
    };
    format!("{name} (pid {}{whose}), which has {what}{more}", holder.pid)
}

/// `ws/cannot-tell`: nobody was seen, and not every entry answered. Never
/// called "in use".
fn not_told(why: Unanswered) -> Blocker {
    let (unanswered, sample) = no_answers(Some(why));
    let in_use = InUse {
        holders: Vec::new(),
        unanswered,
        sample,
    };
    Blocker::cannot_tell(
        "ws/cannot-tell",
        format!(
            "whether a program still works in the tree could not be found out: {}",
            unanswered_text(&in_use)
        ),
    )
    .with_in_use(in_use)
}

/// A trash area that is there and is not as ckpt makes it refuses in the plan
/// already.
fn trash_blocker(tree: &Path) -> Option<Blocker> {
    let parent_path = tree.parent()?;
    let parent = match PlatformRootedDir::open(parent_path) {
        Ok(parent) => parent,
        Err(error) => return Some(unopened(parent_path, &error)),
    };
    match parent.metadata(TRASH_DIR) {
        Ok(None) => None,
        Ok(Some(_)) => open_trash(&parent, parent_path, false)
            .err()
            .map(|error| Blocker::from_code(error.code, error.message)),
        Err(error) => Some(Blocker::cannot_tell(
            "ws/cannot-tell",
            format!(
                "{} could not be looked at: {}",
                parent_path.join(TRASH_DIR).display(),
                error.message
            ),
        )),
    }
}

/// The trash directory in `parent`: only this user and SYSTEM may use it
/// (DESIGN B5), because whoever can write there could put something in the
/// tree's place, or under the delete. Made so when it is not there and
/// `create`; one that is there must be so, and one that is not is left
/// alone, whoever made it: ckpt does not take rights away from a folder
/// somebody else may use, and trusts nothing in it.
pub(in crate::reclaim) fn open_trash(
    parent: &PlatformRootedDir,
    parent_path: &Path,
    create: bool,
) -> Result<PlatformRootedDir, CheckpointError> {
    let path = parent_path.join(TRASH_DIR);
    if create && parent.metadata(TRASH_DIR)?.is_none() {
        match parent.create_private_child_root(TRASH_DIR) {
            Ok(root) => return Ok(root),
            // Another reclaim in the same folder made it first.
            Err(error) if error.code == "EEXIST" => {}
            Err(error) => {
                return Err(refusal(
                    "ws/trash-unavailable",
                    format!("cannot create {}: {}", path.display(), error.message),
                    JsonObject::from([("code", JsonValue::from(error.code))]),
                ));
            }
        }
    }
    parent.open_private_child_root(TRASH_DIR).map_err(|error| {
        if error.code != "fs/private-dir-changed" {
            return error;
        }
        let why = error
            .detail
            .get("reason")
            .and_then(JsonValue::as_str)
            .unwrap_or("its owner or access list is not what ckpt gives it")
            .to_string();
        refusal(
            "fs/private-dir-changed",
            format!(
                "the trash area {} is not as private as ckpt makes it ({why}): something else \
                 made it, or someone changed who may use it. Nothing was moved into it or \
                 deleted. Look at what is in it, and at `ckpt ws list` for a reclaim that has \
                 its tree there; when nothing in it is needed, rename or remove the folder and \
                 run the command again",
                path.display()
            ),
            JsonObject::from([
                ("path", JsonValue::from(path.display().to_string())),
                ("reason", JsonValue::from(why)),
            ]),
        )
    })
}

/// Remove the trash directory, if it is empty and still as ckpt made it.
pub(in crate::reclaim) fn remove_trash(parent: &PlatformRootedDir) -> Result<(), CheckpointError> {
    parent.remove_empty_private_child_dir(TRASH_DIR)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_answer(path: &str) -> Unanswered {
        let error = refusal(
            "EACCES",
            format!("open failed for {path:?}"),
            JsonObject::new(),
        );
        Unanswered {
            entries: 7,
            sample: vec![(path.to_string(), error)],
        }
    }

    #[test]
    fn an_entry_without_an_answer_is_cannot_tell_and_never_in_use() {
        let blocker = blocker_of(RemovalCheck::CannotTell(no_answer("a/b.txt"))).unwrap();
        assert!(blocker.cannot_tell);
        assert_eq!(blocker.code, "ws/cannot-tell");
        assert!(blocker
            .message
            .contains("7 entries gave no answer: a/b.txt"));
        assert!(!blocker.message.contains("in use"), "{}", blocker.message);
        let in_use = blocker.in_use.unwrap();
        assert_eq!((in_use.holders.len(), in_use.unanswered), (0, 7));
        assert!(blocker_of(RemovalCheck::NoBlockerSeen).is_none());
    }

    #[test]
    fn what_gave_no_answer_is_shown_beside_the_programs() {
        let program = Holder {
            pid: 4321,
            command: Some("editor.exe".to_string()),
            account: None,
            session: None,
            mine: Some(false),
            how: checkpoint_fs::HeldAs::File,
            path: "a.txt".to_string(),
            entries: 3,
        };
        let blocker = blocker_of(RemovalCheck::Blocked {
            by: vec![program],
            unanswered: Some(no_answer("b.txt")),
        })
        .unwrap();
        assert!(!blocker.cannot_tell);
        assert_eq!(blocker.code, "ws/in-use");
        for part in [
            "editor.exe (pid 4321, another account's), which has a.txt and 2 more",
            "There may be others: 7 entries gave no answer: b.txt",
        ] {
            assert!(blocker.message.contains(part), "{}", blocker.message);
        }
    }

    #[test]
    fn what_could_not_be_looked_at_outranks_a_verdict_and_both_are_told() {
        let verdict = Blocker::verdict("fs/reparse-point-refused", "a tag");
        let unread = Blocker::cannot_tell("ws/cannot-tell", "a locked folder");
        let one = as_one(vec![verdict.clone(), unread]).unwrap();
        assert!(one.cannot_tell && one.code == "ws/cannot-tell");
        assert_eq!(one.message, "a locked folder. Besides, a tag");
        let one = as_one(vec![verdict]).unwrap();
        assert_eq!(
            (one.code, &*one.message),
            ("fs/reparse-point-refused", "a tag")
        );
        assert!(as_one(Vec::new()).is_none());
    }

    /// The trash is made in the folder the workspace is in, so one that
    /// cannot be opened is known in the plan, before anything is saved.
    #[test]
    fn a_parent_folder_that_cannot_be_opened_is_a_blocker() {
        let parent = std::env::temp_dir().join(format!("ckpt-no-parent-{}", std::process::id()));
        let blocker = trash_blocker(&parent.join("alpha")).unwrap();
        assert!(blocker.cannot_tell && blocker.code == "ws/cannot-tell");
        let shown = parent.display().to_string();
        assert!(blocker.message.contains(&shown), "{}", blocker.message);
    }

    #[test]
    fn an_entry_the_survey_could_not_read_is_cannot_tell() {
        let mut found = TreeSurvey::default();
        assert!(survey_blockers(&found).is_empty());
        let why = no_answer("a/b.txt");
        found.unread.entries = why.entries;
        found.unread.sample = why.sample;
        let blockers = survey_blockers(&found);
        assert_eq!(blockers.len(), 1);
        assert!(blockers[0].cannot_tell && blockers[0].code == "ws/cannot-tell");
        assert!(blockers[0].message.contains("a/b.txt"));
    }
}
