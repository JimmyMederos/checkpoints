//! The last look at the tree in the trash, before its first file goes, and who
//! is named when the delete stops all the same (Windows; elsewhere there is
//! nothing to look at).

use super::super::delete::REFUSED_AS_IT_IS;
use super::super::tree_checks::NamedStreams;
use super::*;
use crate::registry::StreamRecord;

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
            if self.purging && blocker.passing() {
                return Err(self.purge_later(&blocker));
            }
            let stopped = self.give_up_as(trash, deleting, &blocker.message, blocker.code);
            return Err(blocker.attach_to(stopped));
        }
        match look.streams {
            Some(found) => self.streams_as_told(trash, deleting, &found),
            None => Ok(()),
        }
    }

    /// Are the named data streams in the tree the ones the user was told of
    /// when they said yes ([`StreamRecord::allows`])? No checkpoint holds
    /// them, so a new one is not deleted without a word.
    fn streams_as_told(
        &mut self,
        trash: &Trash,
        deleting: bool,
        found: &NamedStreams,
    ) -> Result<(), CheckpointError> {
        let Some(sentence) = found.sentence() else {
            return Ok(());
        };
        let found = found.told();
        let info = self.current().reclaim;
        let began = info.as_ref().is_some_and(|info| info.delete_started);
        let told = info.and_then(|info| info.streams).unwrap_or_default();
        if told.allows(&found, began) {
            return Ok(());
        }
        let cannot_tell = began && (told.marks.is_none() || found.marks.is_none());
        let why = if cannot_tell {
            format!(
                "there are too many named data streams to tell whether one was added since the \
                 delete began: now {sentence}"
            )
        } else {
            format!("named data streams were added or changed since the plan: now {sentence}")
        };
        if !deleting {
            let why = if self.stale.is_some() {
                format!("{why}. A stale reclaim deletes no tree with any")
            } else {
                format!("{why}. Copy what you need of them, or run it again to accept that")
            };
            return Err(self.undo_rename_as(trash, &why, "ws/streams-changed"));
        }
        if self.unattended {
            return Err(self.stopped(
                format!(
                    "{why}. They are at {}, and a stale reclaim deletes none that nobody was \
                     told of: copy what you need of them",
                    trash.path.display()
                ),
                "ws/streams-changed",
            ));
        }
        // It cannot go back, and nothing but this message can tell the user.
        // So it counts as told, and the next run goes on.
        self.streams_update(|info| {
            info.streams.get_or_insert_default().tell(found.clone());
            info.add_note(&sentence);
        })?;
        Err(self.stopped(
            format!(
                "{why}. They are at {}: copy what you need of them first",
                trash.path.display()
            ),
            "ws/streams-changed",
        ))
    }

    /// Nothing but the record tells a later run what this one deleted, so it
    /// says that a delete begins, and how it ended ([`Self::streams_deleted`],
    /// or the last record). Where there are no streams it is not written, but
    /// by a stale reclaim, which nobody watches.
    pub(super) fn streams_deleting(&self) -> Result<(), CheckpointError> {
        if !cfg!(windows) {
            return Ok(());
        }
        let told = self.current().reclaim.and_then(|info| info.streams);
        let silent = |told: &StreamRecord| {
            told.entries == 0 && !told.deleting && self.stale.is_none() && !self.unattended
        };
        if told.is_none_or(|told| silent(&told)) {
            return Ok(());
        }
        self.streams_update(|info| {
            if let Some(streams) = info.streams.as_mut() {
                streams.begin();
            }
        })
    }

    /// The delete stopped after `entries` with streams had gone. If this
    /// cannot be written, the record says that a run did not tell.
    pub(super) fn streams_deleted(&self, entries: u64) {
        let streams = self.current().reclaim.and_then(|info| info.streams);
        if streams.is_some_and(|streams| streams.deleting || entries > 0) {
            let _ = self.streams_update(|info| {
                if let Some(streams) = info.streams.as_mut() {
                    streams.end(Some(entries));
                }
            });
        }
    }

    fn streams_update(&self, change: impl Fn(&mut ReclaimInfo)) -> Result<(), CheckpointError> {
        self.registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if let Some(info) = r.reclaim.as_mut().filter(|info| info.op == self.op) {
                    change(info);
                }
                Ok(())
            })
            .map(drop)
    }

    /// The delete stopped at `err`, which a program may explain. What ckpt
    /// itself refuses to delete is no program's doing, so none is looked for.
    pub(super) fn delete_failed(
        &self,
        trash: &Trash,
        why: &str,
        err: &CheckpointError,
    ) -> CheckpointError {
        if REFUSED_AS_IT_IS.contains(&err.code) {
            return self.stopped(why, "ws/delete-failed");
        }
        let Some(who) = tree_checks::who_stopped_the_delete(&trash.path) else {
            return self.stopped(why, "ws/delete-failed");
        };
        let stopped = self.stopped(format!("{why} ({})", who.message), "ws/delete-failed");
        who.attach_to(stopped)
    }
}
