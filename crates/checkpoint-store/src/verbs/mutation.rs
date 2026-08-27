use std::io::Write;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::records::{EntryState, RecordStoreReader};

use crate::heads::HeadStore;
use crate::journal::CommandJournal;
use crate::publish::Publisher;
use crate::record::flatten;

/// How far back a REWIND is confirmed, and how many name suffixes a rescue /
/// default fork may try (`store.mjs:39–44`). INTENTIONALLY ONE SHARED
/// CONSTANT per the conductor ruling: the JS uses the same 1000 for the
/// rewind-confirm walk and both suffix loops because "the two routes are one
/// operation and should not disagree about how far they look".
pub const REWIND_CONFIRM_LIMIT: usize = 1000;

/// The verb-scoped crash seams this module and [`crate::save`] fire — see
/// the module doc. PENDING conductor registration in
/// [`crate::seam::CRASH_POINTS`]; registered names delegate to the seam
/// module automatically (see [`crash_point`]).
pub const VERB_CRASH_POINTS: &[&str] = &[
    "rewound-save:rescue-created-head-unmoved",
    "save:head-moved-journal-unwritten",
    "fork:head-created-current-unmoved",
    "fork:head-created-journal-unwritten",
    "delete:head-removed-journal-unwritten",
    "overwrite:rescue-created-head-unmoved",
    "overwrite:head-moved-journal-unwritten",
];

/// Fire a verb-owned seam. Delegates to [`crate::seam::crash_point`] when
/// the conductor has registered `name` there; otherwise runs the identical
/// env-gated announce-and-abort protocol locally (same env vars, same
/// stdout marker) so kill tests work before the registration lands.
pub(crate) fn crash_point(name: &str) {
    if crate::seam::CRASH_POINTS.contains(&name) {
        return crate::seam::crash_point(name);
    }
    if !VERB_CRASH_POINTS.contains(&name) {
        panic!("unknown crash point: {name}");
    }
    if std::env::var("CHECKPOINT_ALLOW_CRASH_POINTS").as_deref() != Ok("1") {
        return;
    }
    let Ok(target) = std::env::var("CHECKPOINT_CRASH_AT") else {
        return;
    };
    if target != name {
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "CRASH-POINT {name}");
    let _ = out.flush();
    std::process::abort();
}

// ---------------------------------------------------------------------------
// Shared plumbing
// ---------------------------------------------------------------------------

/// The deterministic-clock requirement of every verb: cloned into the head
/// store and the journal so one reading discipline stamps the whole act.
pub trait VerbClock: Fn() -> u64 + Send + Sync + Clone + 'static {}
impl<F: Fn() -> u64 + Send + Sync + Clone + 'static> VerbClock for F {}

pub(super) type Heads<'a> = HeadStore<'a>;

pub(super) fn heads_store<'a, F: VerbClock>(publisher: &'a Publisher, now: F) -> Heads<'a> {
    HeadStore::new(publisher).with_now_epoch_ms(now)
}

pub(super) fn heads_reader(publisher: &Publisher) -> HeadStoreReader {
    HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    )
}

pub(super) fn records_reader(publisher: &Publisher) -> RecordStoreReader {
    RecordStoreReader::new(&publisher.paths().records_dir)
}

pub(super) fn journal(
    root: &std::path::Path,
    now: impl Fn() -> u64 + Send + 'static,
) -> CommandJournal {
    CommandJournal::new(root).with_now_epoch_ms(now)
}

/// A snapshot of the named heads plus which head is current
/// (`#headState`, store.mjs:843–849): `{heads: {name: full-head-json |
/// null}, current: <name|null>}`, deduplicated via first-seen order (the
/// JS `Set`).
pub(crate) fn head_state(
    reader: &HeadStoreReader,
    heads: &Heads<'_>,
    names: &[&str],
) -> Result<JsonObject, CheckpointError> {
    let mut seen: Vec<&str> = Vec::with_capacity(names.len());
    let mut map = JsonObject::new();
    for name in names {
        if seen.contains(name) {
            continue;
        }
        seen.push(name);
        let value = if reader.exists(name).map_err(flatten)? {
            reader.read(name).map_err(flatten)?
        } else {
            JsonValue::Null
        };
        map.set(*name, value);
    }
    let current = match heads.current()? {
        Some(current) => JsonValue::from(current.as_str()),
        None => JsonValue::Null,
    };
    // JS shape: `{heads: {name: json|null, …}, current}` — the named heads
    // live UNDER the "heads" key, beside the pointer.
    let mut state = JsonObject::new();
    state.set("heads", JsonValue::Object(map));
    state.set("current", current);
    Ok(state)
}

/// Convert held-lock notices into notice data rows (`{kind, ...detail}`),
/// the shape the JS lock spreads into each verb receipt.
pub(crate) fn lock_notice_rows(lock: &crate::lock::StoreLock) -> Vec<JsonObject> {
    lock.notices()
        .iter()
        .map(|notice| {
            let mut row = JsonObject::new();
            row.set("kind", JsonValue::from(notice.kind));
            for (key, value) in notice.detail.iter() {
                row.set(key, value.clone());
            }
            row
        })
        .collect()
}

/// Append one command row (`{kind:"command", command, summary, inverse,
/// forward}`); seq/ts come from the journal itself.
pub(crate) fn append_command(
    journal: &CommandJournal,
    command: &str,
    summary: String,
    inverse: JsonObject,
    forward: JsonObject,
) -> Result<(), CheckpointError> {
    let mut entry = JsonObject::new();
    entry.set("kind", JsonValue::from("command"));
    entry.set("command", JsonValue::from(command));
    entry.set("summary", JsonValue::from(summary.as_str()));
    entry.set("inverse", JsonValue::Object(inverse));
    entry.set("forward", JsonValue::Object(forward));
    journal.append(&entry)?;
    Ok(())
}

/// `pre-<basis>-<MMDD>`, sanitized to `[A-Za-z0-9._/-]`, disambiguated with
/// `-2`, `-3`, … up to the shared bound, refusing `head/name-exhausted`
/// when every candidate is taken (`rescueHeadName`, :653–661). Basis is the
/// incoming line's head name.
pub fn rescue_head_name<F: VerbClock>(
    heads: &Heads<'_>,
    basis: &str,
    now: F,
) -> Result<String, CheckpointError> {
    let iso = crate::init::iso_ms_utc(now() as i64);
    // ISO ms UTC: YYYY-MM-DDTHH:MM:SS.mmmZ → [5..7] MM, [8..10] DD.
    let stamp = format!("{}{}", &iso[5..7], &iso[8..10]);
    let base: String = format!("pre-{basis}-{stamp}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if !heads.exists(&base)? {
        return Ok(base);
    }
    // JS: for (counter = 2; counter < 1000; counter++).
    for counter in 2..REWIND_CONFIRM_LIMIT {
        let candidate = format!("{base}-{counter}");
        if !heads.exists(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(refusal(
        "head/name-exhausted",
        format!("cannot derive a free rescue head name from {base}"),
        JsonObject::from([("base", JsonValue::from(base))]),
    ))
}

/// `from-<short serial>-<date>` with the same `-N` exhaustion law as
/// [`rescue_head_name`] (`defaultForkName`, :250–260).
pub(crate) fn default_fork_name<F: VerbClock>(
    heads: &Heads<'_>,
    short_serial: &str,
    now: F,
) -> Result<String, CheckpointError> {
    let day = &crate::init::iso_ms_utc(now() as i64)[..10];
    let base = format!("from-{short_serial}-{day}");
    if !heads.exists(&base)? {
        return Ok(base);
    }
    for counter in 2..REWIND_CONFIRM_LIMIT {
        let candidate = format!("{base}-{counter}");
        if !heads.exists(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(refusal(
        "head/name-exhausted",
        format!("cannot derive a free fork name from {base}"),
        JsonObject::from([("base", JsonValue::from(base))]),
    ))
}

/// The tip a save on this head would DISPLACE, or none when nothing is at
/// risk (`#displacedTip`, store.mjs:599–642):
///
/// 1. needs `previous_checkpoint_id` (a moved head) or nothing is displaced;
/// 2. the O(1) ORDER test: a FORWARD save leaves `previous` OLDER than the
///    tip; only a REWIND leaves `previous` NEWER (string compare of the two
///    record timestamps, exactly the JS `<=`);
/// 3. THEN the bounded ancestry walk confirms the rewind
///    (limit [`REWIND_CONFIRM_LIMIT`]);
/// 4. NOTHING IS DISPLACED IF SOMETHING STILL NAMES THE TIP — Jimmy's clone
///    case: another head AT the previous tip, or reaching it by ancestry,
///    means no rescue and no loss.
pub(crate) fn displaced_tip(
    head_name: &str,
    head_before: &JsonObject,
    records: &RecordStoreReader,
    heads_reader: &HeadStoreReader,
) -> Result<Option<String>, CheckpointError> {
    let Some(previous) = head_before
        .get("previous_checkpoint_id")
        .and_then(JsonValue::as_str)
    else {
        return Ok(None);
    };
    let Some(tip) = head_before.get("checkpoint_id").and_then(JsonValue::as_str) else {
        return Ok(None);
    };

    let tip_id = checkpoint_format::RecordId::new(tip.to_string())?;
    let previous_id = checkpoint_format::RecordId::new(previous.to_string())?;
    let here = records.read_if_present(&tip_id).map_err(flatten)?;
    let there = records.read_if_present(&previous_id).map_err(flatten)?;
    if here.state != EntryState::Present || there.state != EntryState::Present {
        return Ok(None);
    }
    let here_ts = here.record.as_ref().and_then(|r| r.ts()).unwrap_or("");
    let there_ts = there.record.as_ref().and_then(|r| r.ts()).unwrap_or("");
    // A parent is older than its child. Only a rewind leaves `previous` NEWER.
    if there_ts <= here_ts {
        return Ok(None);
    }

    let back = records
        .traverse(previous, Some(REWIND_CONFIRM_LIMIT))
        .map_err(flatten)?;
    if !back.entries.iter().any(|entry| entry.id.as_str() == tip) {
        return Ok(None);
    }

    for other in heads_reader.list().map_err(flatten)? {
        let Some(other_object) = other.as_object() else {
            continue;
        };
        let other_name = other_object.get("name").and_then(JsonValue::as_str);
        if other_name == Some(head_name) {
            continue;
        }
        let Some(other_tip) = other_object
            .get("checkpoint_id")
            .and_then(JsonValue::as_str)
        else {
            continue;
        };
        if other_tip == previous {
            return Ok(None);
        }
        let line = records
            .traverse(other_tip, Some(REWIND_CONFIRM_LIMIT))
            .map_err(flatten)?;
        if line
            .entries
            .iter()
            .any(|entry| entry.id.as_str() == previous)
        {
            return Ok(None);
        }
    }
    Ok(Some(previous.to_string()))
}

// ---------------------------------------------------------------------------
// fork
// ---------------------------------------------------------------------------
