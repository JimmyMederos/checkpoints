//! What a save has to know of the journal: the digest of the last row, the
//! next `seq`, and whether the head's move is on record. One read of the whole
//! file finds it, and no row has to stay in memory for it.
//!
//! [`super::CommandJournal`] keeps it from the first use to the last, and that
//! no longer than one hold of the store lock: once the lock is free another
//! process may write to the journal, and no length, time or number of the file
//! proves on every file system that it did not.

use std::collections::HashSet;

use checkpoint_format::{canonical_bytes, sha256_hex, CheckpointError, JsonObject, JsonValue};
use checkpoint_history::{JournalDamage, JournalReader};

use crate::record::flatten;

#[cfg(test)]
thread_local! {
    /// How often this thread read the whole journal for its end.
    pub(crate) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Default)]
pub(crate) struct JournalEnd {
    /// The digest of the last row.
    tail: Option<JsonValue>,
    pub(crate) highest_seq: i64,
    pub(crate) torn: bool,
    pub(crate) unterminated_tail: bool,
    pub(crate) damage: Option<JournalDamage>,
    /// Every head move on record ([`move_key`]).
    moves: HashSet<String>,
}

impl JournalEnd {
    pub(super) fn read(reader: &JournalReader) -> Result<Self, CheckpointError> {
        #[cfg(test)]
        READS.set(READS.get() + 1);
        let mut end = JournalEnd::default();
        let mut last = None;
        let scan = reader
            .scan_each(|_, row| {
                end.note(&row);
                last = Some(row);
            })
            .map_err(flatten)?;
        end.tail = Some(tail_digest(last.as_ref())?);
        end.highest_seq = scan.highest_seq;
        end.torn = scan.torn.is_some();
        end.unterminated_tail = scan.unterminated_tail;
        end.damage = scan.damage;
        Ok(end)
    }

    /// `row` is the last line now, and every line is whole.
    pub(super) fn appended(&mut self, row: &JsonValue) -> Result<(), CheckpointError> {
        self.torn = false;
        self.unterminated_tail = false;
        self.note(row);
        self.tail = Some(tail_digest(Some(row))?);
        Ok(())
    }

    fn note(&mut self, row: &JsonValue) {
        let Some(row) = row.as_object() else {
            return;
        };
        if let Some(seq) = row.get("seq").and_then(JsonValue::as_int) {
            self.highest_seq = self.highest_seq.max(seq);
        }
        let forward = row.get("forward").and_then(JsonValue::as_object);
        let heads = forward.and_then(|forward| forward.get("heads")?.as_object());
        for (name, head) in heads.iter().flat_map(|heads| heads.iter()) {
            self.moves
                .extend(head.as_object().and_then(|head| move_key(name, head)));
        }
    }

    /// The digest of the last row, null without one.
    pub(crate) fn tail(&self) -> JsonValue {
        self.tail.clone().unwrap_or(JsonValue::Null)
    }

    /// Whether some row moved head `name` to where `live` is.
    pub(crate) fn records(&self, name: &str, live: &JsonObject) -> bool {
        move_key(name, live).is_some_and(|key| self.moves.contains(&key))
    }
}

/// A head by its name, its checkpoint and the one before. `None` for a head
/// that no save writes, which only costs a notice later on.
fn move_key(name: &str, head: &JsonObject) -> Option<String> {
    let id = |field| match head.get(field) {
        None => Some("absent"),
        Some(JsonValue::Null) => Some("null"),
        Some(value) => value.as_str(),
    };
    let (tip, before) = (id("checkpoint_id")?, id("previous_checkpoint_id")?);
    Some(format!("{tip} {before} {name}"))
}

pub(crate) fn tail_digest(row: Option<&JsonValue>) -> Result<JsonValue, CheckpointError> {
    row.map(|row| canonical_bytes(row).map(|bytes| JsonValue::from(sha256_hex(&bytes))))
        .transpose()
        .map(|value| value.unwrap_or(JsonValue::Null))
}
