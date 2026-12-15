//! The activity evidence on Windows (DESIGN B4, B8).

use std::path::Path;
use std::time::SystemTime;

use checkpoint_fs::{HolderOptions, PlatformRootedDir, TreeChanges};

use super::journal::{self, Seen};
use super::{Activity, StaleBlock};
use crate::registry::Registry;

/// Which entries of the tree say when it last changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Whole,
    /// All but its top folder, which moving the tree changes; of that, only
    /// when an entry last came or went.
    BelowTheTop,
}

/// One look at every entry: when it changed and who owns it. `None`: the tree
/// could not be opened.
fn look(tree: &Path) -> Result<TreeChanges, String> {
    let _step = crate::reclaim::progress_step("looking at when the tree last changed");
    let root = PlatformRootedDir::open(tree).map_err(|error| error.message)?;
    Ok(root.tree_changes(HolderOptions::default().workers))
}

/// [`super::observe`] on Windows, without the programs, which
/// `reclaim::who_uses` looks for.
pub(crate) fn observe(registry: &Registry, tree: &Path, part: Part) -> Activity {
    let mut activity = Activity::default();
    let found = match look(tree) {
        Ok(found) => found,
        Err(why) => {
            activity.unreadable = 1;
            activity.unreadable_sample.push(format!(". ({why})"));
            return activity;
        }
    };
    owners_and_unread(&found, &mut activity);
    activity.entries = found.entries;
    let below = std::iter::once(&found.below);
    let top = (part == Part::Whole).then_some(&found.top);
    let newest: Vec<_> = below.chain(top).collect();
    // An entry that came to the top folder or went from it moves its last write
    // time as well, and a move of the tree does not. So after the move that
    // time still tells, and it is asked before it too: a tree that it would
    // send back is not moved.
    let written = found.top_written.map(|at| (at, ".".to_string()));
    let change = newest.iter().filter_map(|n| n.change.as_ref());
    let change = change.chain(written.as_ref()).max();
    // A folder with nothing in it: nothing below it changed.
    activity.newest_change = change
        .cloned()
        .or_else(|| Some((SystemTime::UNIX_EPOCH, ".".into())));
    let usn = newest.iter().filter_map(|n| n.usn.as_ref()).max();
    let unnumbered = &found.unnumbered;
    let first = unnumbered.sample.first().map_or(".", |(path, ())| path);
    let seen = Seen {
        volume: found.volume,
        journal: found.journal.map(|j| (j.id, j.next_usn)),
        newest: usn.map(|(usn, path)| (*usn, path.as_str())),
        unnumbered: (unnumbered.entries > 0).then_some((unnumbered.entries, first)),
    };
    let samples = journal::read(registry.store());
    activity.volume = Some(found.volume);
    activity.quiet = Some(journal::judge(
        &samples,
        &seen,
        journal::ms(SystemTime::now()),
    ));
    activity
}

fn owners_and_unread(found: &TreeChanges, activity: &mut Activity) {
    activity.foreign_owned = found.foreign.entries;
    activity.foreign_sample = found.foreign.sample.clone();
    activity.unreadable = found.unread.entries;
    let sample = found.unread.sample.iter();
    activity.unreadable_sample = sample
        .map(|(path, error)| format!("{path} ({})", error.message))
        .collect();
}

/// [`super::stale_blocker`] on Windows: an entry of another account, an entry
/// that cannot be looked at, or a program that uses the tree. "No program uses
/// it" comes only from a whole, fresh look at every entry that answered.
/// There is no `sudo` to ask.
pub(crate) fn stale_blocker(tree: &Path, _sudo_scan: bool) -> Option<StaleBlock> {
    let found = match look(tree) {
        Ok(found) => found,
        Err(why) => {
            let why = format!("{} could not be opened: {why}", tree.display());
            return Some(StaleBlock::new(why, "ws/cannot-tell"));
        }
    };
    if found.foreign.entries > 0 {
        let why = format!(
            "{} entries in it are owned by another account ({}, ...)",
            found.foreign.entries, found.foreign.sample[0].0
        );
        return Some(StaleBlock::new(why, "ws/stale-in-use"));
    }
    if found.unread.entries > 0 {
        let (path, error) = &found.unread.sample[0];
        let why = format!(
            "whether anything is using it cannot be told: {} entries could not be looked at \
             ({path}: {})",
            found.unread.entries, error.message
        );
        return Some(StaleBlock::new(why, "ws/cannot-tell"));
    }
    let blocker = crate::reclaim::who_uses(tree)?;
    let passing = blocker.passing();
    let code = match blocker.cannot_tell {
        true => "ws/cannot-tell",
        false => "ws/stale-in-use",
    };
    Some(StaleBlock {
        in_use: blocker.in_use,
        passing,
        ..StaleBlock::new(blocker.message, code)
    })
}
