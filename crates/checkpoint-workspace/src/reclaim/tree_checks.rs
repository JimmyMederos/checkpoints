//! What a reclaim must know about a tree on Windows and nowhere else: who
//! uses it, and what in it a removal would refuse or lose.
//!
//! Linux deletes a tree under a running program; Windows does not. A rename of
//! the tree fails while anything in it is open, and a delete stops at the
//! first file a program runs, has loaded or writes, with the rest already
//! gone. So on Windows a reclaim looks before it acts, names the programs in
//! the way, and refuses while the tree is whole:
//!
//! - [`plan_checks`]: every entry that a removal would refuse
//!   (`RootedDir::survey_for_removal`), the programs that would stop a delete
//!   half way (`RootedDir::removal_blockers`), ckpt's own working directory,
//!   the trash area. The plan and the dry run ask this.
//! - [`still_free`]: the programs again, after the rescue, which takes long.
//! - [`who_uses`]: every program, also one that only reads. The unattended
//!   reclaim (`--stale`) asks this before and after it moves a tree.
//! - [`rename`]: the move to the trash and back. It is the one check without
//!   a window: Windows refuses it while anything beneath the tree is open. A
//!   virus scanner may be passing through, so it is tried for two seconds.
//! - [`who_stopped_the_rename`]: names who.
//! - [`last_look`]: entries and programs once more, in the trash, where nothing
//!   can open the tree by its old path, before the first file goes.
//!
//! A look that gets no answer is never "in use" and never "free": it is
//! `ws/cannot-tell`, and refuses. On Linux and macOS every function here does
//! what the engine did without it.

use std::collections::BTreeSet;

use checkpoint_format::{JsonObject, JsonValue};

use crate::registry::StreamRecord;

#[cfg(not(windows))]
#[path = "tree_checks/elsewhere.rs"]
mod platform;
#[cfg(windows)]
#[path = "tree_checks/windows.rs"]
mod platform;

#[cfg(windows)]
pub(super) use platform::free_to_recycle;
pub(super) use platform::{
    last_look, open_trash, patiently, plan_checks, remove_trash, rename, still_free,
    who_stopped_the_delete, who_stopped_the_rename, who_uses,
};

/// A program that uses the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holding {
    pub pid: u32,
    /// Its file name, when it is known.
    pub command: Option<String>,
    /// Does it run as this user? `None`: not known.
    pub mine: Option<bool>,
    /// What it uses: `directory`, `file` or `stream` (a named data stream).
    pub how: &'static str,
    /// The first entry it uses, relative to the tree (`.`: the tree itself).
    pub path: String,
    /// How many entries it uses.
    pub entries: u64,
}

/// An entry that gave no answer, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoAnswer {
    pub path: String,
    pub code: String,
    pub message: String,
}

/// Who was seen using a tree, and what gave no answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InUse {
    /// One row per program.
    pub holders: Vec<Holding>,
    /// How many entries gave no answer; `sample` holds the first few.
    pub unanswered: u64,
    pub sample: Vec<NoAnswer>,
}

/// Entries that carry named data streams (Windows alternate data streams),
/// which no checkpoint holds: they go with the tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamedStreams {
    pub entries: u64,
    /// The first few, with the names of their streams.
    pub sample: Vec<(String, Vec<String>)>,
    /// The first of those that are neither the tree's top nor in something
    /// ignored, and how many there are.
    pub in_data: Option<(String, Vec<String>, u64)>,
    /// All of them, to compare with another look ([`NamedStreams::told`]).
    pub seen: [u64; 4],
    /// One mark for each; `None`: there are too many to keep.
    pub marks: Option<BTreeSet<u64>>,
}

/// What [`plan_checks`] found.
#[derive(Debug, Default)]
pub(super) struct Checks {
    pub blockers: Vec<super::Blocker>,
    /// `None`: not looked at (every platform but Windows).
    pub streams: Option<NamedStreams>,
}

/// What [`last_look`] found.
#[derive(Debug, Default)]
pub(super) struct LastLook {
    /// `None`: nothing stops the delete.
    pub blocker: Option<super::Blocker>,
    /// The streams that would go; `None` where that is not looked at.
    pub streams: Option<NamedStreams>,
}

/// What the message of a rename that no program explains ends with.
pub(super) const RENAME_HINT: &str = if cfg!(windows) {
    "No program was seen using the tree, so look at who may move and delete it (its access \
     list), and run the command again"
} else {
    "(On Windows a process holding files open in the tree is the usual cause: close it and \
     retry.)"
};

fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

impl InUse {
    /// Put `holders` and `unanswered` into a refusal's detail or a blocker.
    pub fn describe_into(&self, detail: &mut JsonObject) {
        let holders = self.holders.iter().map(|holder| {
            JsonValue::Object(JsonObject::from([
                ("pid", count(holder.pid.into())),
                (
                    "command",
                    holder
                        .command
                        .as_deref()
                        .map_or(JsonValue::Null, JsonValue::from),
                ),
                ("mine", holder.mine.map_or(JsonValue::Null, JsonValue::Bool)),
                ("how", JsonValue::from(holder.how)),
                ("path", JsonValue::from(holder.path.as_str())),
                ("entries", count(holder.entries)),
            ]))
        });
        let sample = self.sample.iter().map(|entry| {
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(entry.path.as_str())),
                ("code", JsonValue::from(entry.code.as_str())),
                ("message", JsonValue::from(entry.message.as_str())),
            ]))
        });
        detail.set("holders", JsonValue::Array(holders.collect()));
        detail.set(
            "unanswered",
            JsonValue::Object(JsonObject::from([
                ("entries", count(self.unanswered)),
                ("sample", JsonValue::Array(sample.collect())),
            ])),
        );
    }
}

impl NamedStreams {
    /// What the record keeps of them, so that a later look can be compared
    /// with what the user was told.
    pub(super) fn told(&self) -> StreamRecord {
        let [a, b, c, d] = self.seen;
        StreamRecord {
            entries: self.entries,
            seen: format!("{a:016x}{b:016x}{c:016x}{d:016x}"),
            marks: self.marks.clone(),
            ..StreamRecord::default()
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let sample = self.sample.iter().map(|(path, streams)| {
            let streams = streams.iter().map(|name| JsonValue::from(name.as_str()));
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(path.as_str())),
                ("streams", JsonValue::Array(streams.collect())),
            ]))
        });
        JsonValue::Object(JsonObject::from([
            ("entries", count(self.entries)),
            ("sample", JsonValue::Array(sample.collect())),
        ]))
    }

    /// What the plan and the record say of them; `None` when there are none.
    pub fn sentence(&self) -> Option<String> {
        if self.entries == 0 {
            return None;
        }
        let shown: Vec<String> = self
            .sample
            .iter()
            .take(3)
            .map(|(path, streams)| format!("{path} ({})", streams.join(", ")))
            .collect();
        let more = self.entries.saturating_sub(shown.len() as u64);
        Some(format!(
            "{} entr{} named data streams (alternate data), which no checkpoint holds and which \
             are deleted with the tree: {}{}",
            self.entries,
            if self.entries == 1 {
                "y carries"
            } else {
                "ies carry"
            },
            shown.join("; "),
            if more > 0 {
                format!("; and {more} more")
            } else {
                String::new()
            }
        ))
    }
}
