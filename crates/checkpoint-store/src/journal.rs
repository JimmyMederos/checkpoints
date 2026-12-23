//! `CommandJournal` — the WRITE half of the command journal, plus the
//! travel-target machinery undo/redo consume.
//!
//! The READ-pure nucleus (torn-tail scan law, undo/redo target algebra,
//! anti-crutch checks, picker/describe rendering) lives in
//! checkpoint-history's [`checkpoint_history::journal::JournalReader`].
//! This module owns every
//! mutation and delegates its reads to that reader — one torn-line law,
//! enforced once.
//!
//! The law:
//!
//! - `<root>/journal.jsonl`; each row canonical JSON of
//!   `{seq, ts, kind, command, summary, inverse?, forward?, target_seq?}`.
//! - **SEQ IS A MONOTONE COUNTER, NOT A ROW COUNT**: the next seq
//!   is max existing integer seq + 1, seeded at 1 — thinning/hide-window row
//!   removal must never walk the counter backwards into a seq a surviving
//!   undo entry still points at (`target_seq` resolution would then reverse
//!   A DIFFERENT COMMAND than the operator asked for).
//! - Appends are rooted. On macOS they sync the file and its parent before
//!   returning. The heads are the authority on store state: an interruption
//!   between a head effect and the append can still leave the row absent.
//! - **TORN-TAIL LAW**: a crash can tear only the LAST line, and leaves it
//!   without its newline. It is tolerated AND REPORTED as data. Any other
//!   line that does not parse is damage. A read of the whole journal refuses
//!   it (`journal/torn-interior`); an append leaves every byte of it where it
//!   is, goes on after it, and hands back a notice, because a damaged history
//!   is no reason to leave today's files unsaved. Undo and redo do not reach
//!   back past it. Absent file reads as empty; an UNREADABLE file propagates
//!   rather than reading as "no entries".
//! - **HEAL BEFORE APPENDING PAST THE TAIL**: merely tolerating a
//!   torn tail on read is not enough — append once and it stops being the
//!   last line, and reads as damage from then on. The first write after a crash rewrites the log without the torn line,
//!   then syncs the directory after appending and syncing the new row.
//!
//! # Composition with the lock
//!
//! Exactly like [`crate::heads::HeadStore`], this store takes NO lock inside
//! itself: every mutating VERB wraps its whole body in
//! [`crate::lock::with_lock`] (the lock covers "journal heal" among the
//! wrapped mutations). Reads stay lock-free. See
//! the integration tests for the composed shape.
//!
//! # Notes
//!
//! - **seq integrality**: a float-valued integer (`3.0`) would count as an
//!   integer seq in ECMAScript; the counter counts only true `Int` seqs.
//!   Rows written by this engine are always integer-valued, so this can only
//!   differ on hand-forged rows.
//! - **entry spread**: `{seq, ts, ...entry}` puts the caller's spread LAST,
//!   so a caller field CAN override the computed `seq`/`ts` — preserved
//!   verbatim (canonical bytes make the key order invisible anyway).

use std::cell::{RefCell, RefMut};
use std::path::{Path, PathBuf};

use checkpoint_format::{canonical_bytes, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{rooted::AppendParentSync, PlatformRootedDir, PublishOptions};
use checkpoint_history::{JournalDamage, JournalReader};

mod end;

#[cfg(test)]
pub(crate) use end::READS;
pub(crate) use end::{tail_digest, JournalEnd};

use crate::lock::StoreLock;
use crate::publish::Publisher;
use crate::record::flatten;

/// The journal's file name (`path.join(storeRoot, "journal.jsonl")`).
pub const JOURNAL_FILE: &str = "journal.jsonl";

/// The kill seam between publishing the healed prefix and appending the row.
/// A named public constant so the coverage law can bind the
/// proof suite to the product without stringly-tiled duplication.
pub const JOURNAL_HEAL_CRASH_POINT: &str = "journal:heal-rewritten-append-unwritten";

pub use checkpoint_history::journal::{
    assert_reversible, describe_entry, human_age, JournalKind, JournalScan,
};

#[cfg(test)]
thread_local! {
    pub(crate) static FORCE_SYNC_APPENDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn sync_each_append() -> bool {
    #[cfg(test)]
    if FORCE_SYNC_APPENDS.get() {
        return true;
    }
    cfg!(target_os = "macos")
}

/// What a receipt says when the journal it added to has damaged lines.
pub(crate) fn damage_notice(damage: &JournalDamage) -> JsonObject {
    let lines: Vec<String> = damage.lines.iter().map(usize::to_string).collect();
    JsonObject::from([
        ("level", JsonValue::from("loud")),
        ("code", JsonValue::from("journal/damaged-line")),
        (
            "message",
            JsonValue::from(format!(
                "the journal has {} damaged line{} ({}). Saves are not affected, and nothing was \
                 taken out of the journal. `ckpt undo` does not go back past the damage and \
                 `ckpt gc` does not run until it is mended; `ckpt verify` says what is wrong",
                lines.len(),
                if lines.len() == 1 { "" } else { "s" },
                lines.join(", "),
            )),
        ),
        (
            "lines",
            JsonValue::Array(
                damage
                    .lines
                    .iter()
                    .map(|line| JsonValue::Int(*line as i64))
                    .collect(),
            ),
        ),
    ])
}

/// The write side of the command journal over the platform-selected rooted
/// authority. Timestamps come from the injected clock (deterministic in
/// tests); production keeps the system
/// clock.
///
/// One that a verb opens with the store lock it holds ([`Self::with_publisher`])
/// remembers the end of the file, and cannot be used once the lock is given up.
/// Any other reads the file anew for each append.
pub struct CommandJournal<'lock> {
    root: PathBuf,
    authority: Option<PlatformRootedDir>,
    held: Option<&'lock StoreLock>,
    end: RefCell<Option<JournalEnd>>,
    now_epoch_ms: Box<dyn Fn() -> u64 + Send>,
}

impl<'lock> CommandJournal<'lock> {
    /// `new CommandJournal({storeRoot})`. The root directory itself must
    /// exist or be creatable; [`Self::append`] ensures it.
    pub fn new(root: impl AsRef<Path>) -> Self {
        CommandJournal {
            root: root.as_ref().to_path_buf(),
            authority: None,
            held: None,
            end: RefCell::default(),
            now_epoch_ms: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or_default()
            }),
        }
    }

    /// A history writer uses the same authority for the head durability
    /// barrier and the journal it appends after that barrier.
    pub(crate) fn for_history(
        publisher: &Publisher,
        held: &'lock StoreLock,
        now: impl Fn() -> u64 + Send + 'static,
    ) -> Result<Self, CheckpointError> {
        publisher.rooted().check_append_target(JOURNAL_FILE)?;
        Self::with_publisher(publisher, held, now)
    }

    /// Bind save intents, their journal scans and their appends to the same root.
    pub(crate) fn with_publisher(
        publisher: &Publisher,
        held: &'lock StoreLock,
        now: impl Fn() -> u64 + Send + 'static,
    ) -> Result<Self, CheckpointError> {
        let mut journal = Self::new(&publisher.paths().root).with_now_epoch_ms(now);
        journal.authority = Some(publisher.rooted().try_clone()?);
        journal.held = Some(held);
        Ok(journal)
    }

    /// Inject the clock (tests stamp fixed ISO timestamps).
    pub fn with_now_epoch_ms(mut self, now: impl Fn() -> u64 + Send + 'static) -> Self {
        self.now_epoch_ms = Box::new(now);
        self
    }

    fn now_iso(&self) -> String {
        crate::init::iso_ms_utc((self.now_epoch_ms)() as i64)
    }

    /// The journal file's path.
    pub fn file(&self) -> PathBuf {
        self.root.join(JOURNAL_FILE)
    }

    /// The read nucleus this lane delegates to (bounded role budgets;
    /// lock-free like every read).
    fn reader(&self) -> Result<JournalReader, CheckpointError> {
        match &self.authority {
            Some(authority) => JournalReader::from_authority(authority, &self.root),
            None => Ok(JournalReader::new(&self.root)),
        }
    }

    /// Parse the log, tolerating the ONE torn line a crash can leave
    /// (`#scan`). Absent = empty; unreadable or torn-INTERIOR propagates —
    /// neither ever reads as a clean journal.
    pub fn scan(&self) -> Result<JournalScan, CheckpointError> {
        self.reader()?.scan().map_err(flatten)
    }

    /// [`Self::scan`] that passes over damaged lines and reports them.
    pub(crate) fn scan_past_damage(&self) -> Result<JournalScan, CheckpointError> {
        self.reader()?.scan_past_damage().map_err(flatten)
    }

    /// What a save needs of the journal, read once for each hold of the lock.
    pub(crate) fn end(&self) -> Result<RefMut<'_, JournalEnd>, CheckpointError> {
        let end = self.take_end(&self.reader()?)?;
        Ok(RefMut::map(self.end.borrow_mut(), |known| {
            known.insert(end)
        }))
    }

    /// The end of the file, no longer remembered. Without the lock, what was
    /// remembered says nothing.
    fn take_end(&self, reader: &JournalReader) -> Result<JournalEnd, CheckpointError> {
        match self.end.take().filter(|_| self.held.is_some()) {
            Some(end) => Ok(end),
            None => JournalEnd::read(reader),
        }
    }

    /// Every parsed row (`entries`).
    pub fn entries(&self) -> Result<Vec<JsonValue>, CheckpointError> {
        Ok(self.scan()?.rows)
    }

    /// The most recent entry, or none (`last`).
    pub fn last(&self) -> Result<Option<JsonValue>, CheckpointError> {
        Ok(self.entries()?.into_iter().last())
    }

    /// Record a completed command (`append`, :106–156). `inverse` inside
    /// `entry` is the head operation that reverses it; an entry without one
    /// is recorded but declared irreversible rather than silently
    /// un-undoable. Returns the full row as written.
    ///
    /// Callers run this under the real store lock ([`crate::lock`]) — the
    /// verb wraps, the library does not.
    pub fn append(&self, entry: &JsonObject) -> Result<JsonValue, CheckpointError> {
        Ok(self.append_noting_damage(entry)?.0)
    }

    /// [`Self::append`], plus the notice its receipt must carry when the
    /// journal has damaged lines.
    pub(crate) fn append_noting_damage(
        &self,
        entry: &JsonObject,
    ) -> Result<(JsonValue, Option<JsonObject>), CheckpointError> {
        if let Some(authority) = &self.authority {
            // Replay may already see the desired names after a rename or
            // unlink whose sync failed. Sync both head directories even
            // when this run skipped every head effect.
            authority.sync_directory("heads")?;
            authority.sync_directory("")?;
        }
        self.append_with_sync(entry, sync_each_append())
    }

    pub(crate) fn append_synced(
        &self,
        entry: &JsonObject,
    ) -> Result<(JsonValue, Option<JsonObject>), CheckpointError> {
        self.append_with_sync(entry, true)
    }

    fn append_with_sync(
        &self,
        entry: &JsonObject,
        sync_each: bool,
    ) -> Result<(JsonValue, Option<JsonObject>), CheckpointError> {
        let opened;
        let authority = match &self.authority {
            Some(authority) => authority,
            None => {
                #[cfg(target_os = "macos")]
                {
                    opened = crate::init::open_or_create_writable_store_root(&self.root)?;
                }
                #[cfg(not(target_os = "macos"))]
                {
                    std::fs::create_dir_all(&self.root).map_err(|e| {
                        checkpoint_fs::error::io(
                            e,
                            "ensure store root",
                            &self.root.display().to_string(),
                        )
                    })?;
                    opened = PlatformRootedDir::open(&self.root)?;
                }
                &opened
            }
        };
        // Taken, before the first byte is written: an append that stops half way
        // leaves a file that has to be read again.
        let mut end = self.take_end(&JournalReader::from_authority(authority, &self.root)?)?;

        // HEAL THE TORN TAIL BEFORE WRITING PAST IT: an append
        // would convert the tail tear into an interior tear permanently, so
        // the first write after a crash rewrites the log WITHOUT the torn
        // line via staging, file sync and rename. Sync the directory only
        // after writing the new row, including when repair replaced the file.
        // The rewrite keeps only lines that parse, so a journal with damaged
        // lines is never rewritten: its torn line gets a newline and stays.
        let heal = end.torn && end.damage.is_none();
        if heal {
            let scan = JournalReader::from_authority(authority, &self.root)?
                .scan()
                .map_err(flatten)?;
            let mut payload =
                Vec::with_capacity(scan.intact.iter().map(|line| line.len() + 1).sum::<usize>());
            for line in &scan.intact {
                payload.extend_from_slice(line.as_bytes());
                payload.push(b'\n');
            }
            authority.publish_synced_file_at_root(JOURNAL_FILE, &payload)?;
        } else if end.unterminated_tail {
            // Keep the exact bytes of the last line and make the separator
            // durable before appending the next row.
            authority.append_regular_file_with_parent_sync(
                JOURNAL_FILE,
                b"\n",
                true,
                AppendParentSync::Deferred,
            )?;
        }

        // Kill window: tail repair (or the separator) LANDED but the new
        // row is not yet appended. Post-mortem law: the journal is the
        // intact prefix, every line terminated — parseable, a torn line gone,
        // a blank tail kept as blank lines, no half state.
        crate::seam::crash_point(JOURNAL_HEAL_CRASH_POINT);

        // A torn line that was kept is damage from now on: the notice names it.
        let mut damage = end.damage.clone();
        let kept_torn = end.torn && !heal;
        if let (true, Some(damage)) = (kept_torn, &mut damage) {
            damage.lines.push(damage.total_lines);
        }

        // SEQ IS A MONOTONE COUNTER, NOT A ROW COUNT: the highest one the
        // file can have held + 1, seeded at 1. Row removal from the OLD end
        // cannot walk this backwards. A torn line kept above counts too.
        let seq = end.highest_seq.saturating_add(1 + i64::from(kept_torn));

        // {seq, ts, ...entry} — the spread comes LAST, so
        // caller fields override; canonical bytes order keys canonically.
        let mut row = JsonObject::from([
            ("seq", JsonValue::Int(seq)),
            ("ts", JsonValue::from(self.now_iso())),
        ]);
        for (key, value) in entry.iter() {
            row.set(key, value.clone());
        }
        let row = JsonValue::Object(row);

        let mut bytes = canonical_bytes(&row)?;
        bytes.push(b'\n');
        if authority.metadata(JOURNAL_FILE)?.is_none() {
            // The head may already be visible. Publish a complete, synced
            // first row before the directory barrier so a failed barrier
            // leaves the row available to a retry that sees an unchanged head.
            authority.revalidate_binding()?;
            authority.durable_write_noreplace(
                JOURNAL_FILE,
                &bytes,
                None,
                PublishOptions::DURABLE,
            )?;
        } else {
            let sync = sync_each || end.torn || end.unterminated_tail;
            authority.append_regular_file_with_parent_sync(
                JOURNAL_FILE,
                &bytes,
                sync,
                AppendParentSync::AfterWrite,
            )?;
        }
        if damage.is_none() {
            end.appended(&row)?;
            self.end.replace(Some(end));
        }
        Ok((row, damage.as_ref().map(damage_notice)))
    }

    // -- travel-target machinery (delegates; ONE implementation) ------------

    /// The entry an `undo` would reverse: the newest reversible command that
    /// has not already been undone (`undoTarget`, :168–182) — undo marks
    /// `target_seq` undone, redo un-marks.
    pub fn undo_target(&self) -> Result<Option<JsonValue>, CheckpointError> {
        self.reader()?.undo_target().map_err(flatten)
    }

    /// The entry a `redo` would re-apply: the most recently undone command,
    /// the undo-stack pop (`redoTarget`, :185–197).
    pub fn redo_target(&self) -> Result<Option<JsonValue>, CheckpointError> {
        self.reader()?.redo_target().map_err(flatten)
    }

    /// ANTI-CRUTCH: was the previous journal entry itself an undo? If so,
    /// this undo is CONSECUTIVE and must escalate instead of stepping
    /// further back.
    pub fn is_consecutive_undo(&self) -> Result<bool, CheckpointError> {
        self.reader()?.is_consecutive_undo().map_err(flatten)
    }

    /// ANTI-CRUTCH, the redo half: the real store commands that have run
    /// since the most recent rewind — once a command has run
    /// there is nothing legitimate left for redo to re-apply.
    pub fn intervening_commands(&self) -> Result<Vec<JsonValue>, CheckpointError> {
        self.reader()?.intervening_commands().map_err(flatten)
    }

    /// The picker an escalation hands over: recent COMMANDS only, newest
    /// first, rows `{seq, ts, command, summary, reversible}`, limit default
    /// 10. Deliberately NOT windowed.
    pub fn picker(&self, limit: Option<i64>) -> Result<Vec<JsonValue>, CheckpointError> {
        self.reader()?.picker(limit).map_err(flatten)
    }
}
