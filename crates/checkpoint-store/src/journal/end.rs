//! What a save has to know of the journal, kept from one use to the next.
//!
//! A save asks for the digest of the last row, the next `seq`, and whether
//! the head's move is on record; no row has to stay in memory for that. The
//! answer is found by one read of the whole file and then carried on by each
//! append, for as long as the [`crate::Publisher`] lives.
//!
//! The store lock is free between two saves, so another process may write to
//! the journal there. [`Stamp`] is compared before every use: a file that is
//! not exactly as this process left it is read again from the start.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use checkpoint_format::{canonical_bytes, sha256_hex, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{backend::file_id, FileId, PlatformRootedDir};
use checkpoint_history::{JournalDamage, JournalReader};

use super::JOURNAL_FILE;
use crate::record::flatten;

#[cfg(test)]
thread_local! {
    /// How often this thread read the whole journal for its end.
    pub(crate) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The end of the journal as one [`crate::Publisher`] knows it.
#[derive(Clone, Default)]
pub(crate) struct KnownEnd(Arc<Mutex<Known>>);

#[derive(Default)]
pub(crate) struct Known {
    /// The file `end` was read from or appended to. `None`: do not use `end`.
    stamp: Option<Stamp>,
    pub(crate) end: JournalEnd,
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

impl KnownEnd {
    /// The end of the journal as it is now. The caller holds the store lock.
    pub(crate) fn read(
        &self,
        authority: &PlatformRootedDir,
        root: &std::path::Path,
    ) -> Result<MutexGuard<'_, Known>, CheckpointError> {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let stamp = Stamp::of(authority);
        if stamp.is_none() || known.stamp != stamp {
            known.stamp = None;
            known.end = JournalEnd::read(&JournalReader::from_authority(authority, root)?)?;
            known.stamp = stamp.filter(|before| Stamp::of(authority).as_ref() == Some(before));
        }
        Ok(known)
    }
}

impl Known {
    /// `row` is the last line now, and every line is whole.
    pub(super) fn appended(
        &mut self,
        authority: &PlatformRootedDir,
        row: &JsonValue,
    ) -> Result<(), CheckpointError> {
        self.stamp = None;
        self.end.torn = false;
        self.end.unterminated_tail = false;
        self.end.note(row);
        self.end.tail = Some(tail_digest(Some(row))?);
        self.stamp = Stamp::of(authority);
        Ok(())
    }

    pub(super) fn forget(&mut self) {
        *self = Known::default();
    }
}

impl JournalEnd {
    fn read(reader: &JournalReader) -> Result<Self, CheckpointError> {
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

/// Which file the journal is, and its length and times. An append changes the
/// length, a repair or a copy put back changes the file, an edit in place the
/// times.
#[derive(PartialEq)]
struct Stamp {
    file: FileId,
    len: u64,
    modified: SystemTime,
    /// The change time, which a program cannot set.
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Stamp {
    /// `None`: there is no journal, or it cannot be told apart from another.
    fn of(authority: &PlatformRootedDir) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let file = authority.open_regular_file(JOURNAL_FILE).ok()??;
        let meta = file.metadata().ok()?;
        Some(Stamp {
            file: file_id(&file).ok()?,
            len: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}
