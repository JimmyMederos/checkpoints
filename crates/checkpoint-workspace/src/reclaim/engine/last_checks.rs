//! The last look at the tree in the trash, before its first file goes, and who
//! is named when the delete stops all the same (Windows; elsewhere there is
//! nothing to look at).

use super::super::tree_checks::NamedStreams;
use super::*;

impl Trash {
    /// The held tree, for the one step that takes it.
    pub(super) fn take_tree(&self) -> Result<PlatformRootedDir, CheckpointError> {
        self.tree.take().ok_or_else(|| {
            refusal(
                "ws/busy",
                "internal: the tree in the trash area is no longer held; nothing was deleted",
                JsonObject::new(),
            )
        })
    }
}

impl Run<'_> {
    /// What would stop the delete part way stops it here, with the tree whole
    /// (moved back, when nothing was deleted before). So do named data streams
    /// the user was not told of.
    pub(super) fn look_before_delete(
        &mut self,
        trash: &Trash,
        deleting: bool,
        known: &Known,
    ) -> Result<(), CheckpointError> {
        let look = tree_checks::last_look(&trash.path, &|rel| known.ignores(rel));
        if let Some(blocker) = look.blocker {
            let stopped = self.give_up_as(trash, deleting, &blocker.message, blocker.code);
            return Err(blocker.attach_to(stopped));
        }
        match look.streams {
            Some(found) => self.streams_as_told(trash, deleting, &found),
            None => Ok(()),
        }
    }

    /// Are the named data streams in the tree the ones the user was told of
    /// when they said yes? No checkpoint holds them, so a new one is not
    /// deleted without a word.
    ///
    /// While nothing is deleted they must be the same. Once files have gone,
    /// fewer are to be expected and no more is asked than that there are not
    /// more of them: what was deleted is counted in the report.
    fn streams_as_told(
        &mut self,
        trash: &Trash,
        deleting: bool,
        found: &NamedStreams,
    ) -> Result<(), CheckpointError> {
        let Some(sentence) = found.sentence() else {
            return Ok(());
        };
        let info = self.current().reclaim;
        let told = info.as_ref().and_then(|info| info.streams.clone());
        let began = info.is_some_and(|info| info.delete_started);
        let as_told = match &told {
            Some(told) if began => {
                let entries = told.split(':').next().and_then(|n| n.parse::<u64>().ok());
                entries.is_some_and(|entries| found.entries <= entries)
            }
            Some(told) => *told == found.told(),
            None => false,
        };
        if as_told {
            return Ok(());
        }
        let why =
            format!("named data streams were added or changed since the plan: now {sentence}");
        if !deleting {
            let why = format!("{why}. Copy what you need of them, or run it again to accept that");
            return Err(self.undo_rename_as(trash, &why, "ws/streams-changed"));
        }
        // It cannot go back, and nothing but this message can tell the user.
        // So it counts as told, and the next run goes on.
        let (op, told) = (self.op.clone(), found.told());
        self.registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if let Some(info) = r.reclaim.as_mut().filter(|info| info.op == op) {
                    info.streams = Some(told.clone());
                    info.add_note(&sentence);
                }
                Ok(())
            })?;
        Err(self.stopped(
            format!(
                "{why}. They are at {}: copy what you need of them first",
                trash.path.display()
            ),
            "ws/streams-changed",
        ))
    }

    /// The delete stopped at something a program may explain.
    pub(super) fn delete_failed(&self, trash: &Trash, why: &str) -> CheckpointError {
        let Some(who) = tree_checks::who_stopped_the_delete(&trash.path) else {
            return self.stopped(why, "ws/delete-failed");
        };
        let stopped = self.stopped(format!("{why} ({})", who.message), "ws/delete-failed");
        who.attach_to(stopped)
    }
}
