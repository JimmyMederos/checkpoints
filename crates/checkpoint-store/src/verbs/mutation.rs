use checkpoint_format::error::refusal;
use checkpoint_format::heads::MAX_HEAD_NAME_LEN;
use checkpoint_format::{sha256_hex, CheckpointError, JsonObject, JsonValue};
use checkpoint_history::heads::{CurrentHead, HeadStoreReader};
use checkpoint_history::records::RecordStoreReader;

use crate::heads::HeadStore;
use crate::journal::CommandJournal;
use crate::publish::Publisher;
use crate::record::flatten;

/// How far back a REWIND is confirmed, and how many name suffixes a rescue /
/// default fork may try. INTENTIONALLY ONE SHARED
/// CONSTANT: the same 1000 is used for the
/// rewind-confirm walk and both suffix loops because "the two routes are one
/// operation and should not disagree about how far they look".
pub const REWIND_CONFIRM_LIMIT: usize = 1000;

/// The verb-scoped crash seams this module and [`crate::save`] fire — see
/// the module doc. Every name is registered in the shared
/// [`crate::seam::CRASH_POINTS`] authority.
pub const VERB_CRASH_POINTS: &[&str] = &[
    "rewound-save:rescue-created-head-unmoved",
    "save:head-moved-current-unwritten",
    "save:head-moved-journal-unwritten",
    "fork:head-created-current-unmoved",
    "fork:head-created-journal-unwritten",
    "delete:head-removed-journal-unwritten",
    "overwrite:rescue-created-head-unmoved",
    "overwrite:head-moved-journal-unwritten",
];

/// Fire a verb-owned seam through the single shared seam protocol.
pub(crate) fn crash_point(name: &str) {
    crate::seam::crash_point(name);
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
) -> CommandJournal<'static> {
    CommandJournal::new(root).with_now_epoch_ms(now)
}

/// A snapshot of the named heads plus which head is current
/// (`#headState`): `{heads: {name: full-head-json |
/// null}, current: <name|null>}`, deduplicated via first-seen order (the
/// ECMAScript `Set`).
pub(crate) fn head_state(
    reader: &HeadStoreReader,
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
    let current = match reader.current().map_err(flatten)? {
        CurrentHead::Name(value) => value,
        CurrentHead::Absent | CurrentHead::NoName => JsonValue::Null,
    };
    // Shape: `{heads: {name: json|null, …}, current}` — the named heads
    // live UNDER the "heads" key, beside the pointer.
    let mut state = JsonObject::new();
    state.set("heads", JsonValue::Object(map));
    state.set("current", current);
    Ok(state)
}

/// Convert held-lock notices into notice data rows (`{kind, ...detail}`),
/// the shape the lock spreads into each verb receipt.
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
/// forward}`); seq/ts come from the journal itself. Returns the notice for
/// the receipt when the journal has damaged lines.
pub(crate) fn append_command(
    journal: &CommandJournal<'_>,
    command: &str,
    summary: String,
    inverse: JsonObject,
    forward: JsonObject,
) -> Result<Option<JsonObject>, CheckpointError> {
    let mut entry = JsonObject::new();
    entry.set("kind", JsonValue::from("command"));
    entry.set("command", JsonValue::from(command));
    entry.set("summary", JsonValue::from(summary.as_str()));
    entry.set("inverse", JsonValue::Object(inverse));
    entry.set("forward", JsonValue::Object(forward));
    Ok(journal.append_noting_damage(&entry)?.1)
}

/// `pre-<basis>-<MMDD>`, sanitized to `[A-Za-z0-9._/-]`, disambiguated with
/// `-2`, `-3`, … up to the shared bound, refusing `head/name-exhausted`
/// when every candidate is taken. Basis is the head whose line the rescue
/// preserves (an overwrite, a rewound save) or the verb that displaced the
/// tree (`load`, `take`, `restore`, `abort`).
///
/// Any candidate that fits within [`MAX_HEAD_NAME_LEN`] (128) keeps its exact
/// unhashed spelling (`pre-<basis>-<MMDD>` and any `-N` suffix that still fits).
/// When a candidate would exceed 128 characters, the sanitized basis is
/// deterministically shortened to a prefix plus an 8-hex SHA-256 tag of the
/// original basis (with room for `-999`), keeping every candidate within the
/// head-name limit and distinct across long bases sharing a prefix
/// (docs/HAZARDS.md H174).
pub fn rescue_head_name<F: VerbClock>(
    heads: &Heads<'_>,
    basis: &str,
    now: F,
) -> Result<String, CheckpointError> {
    const PREFIX: &str = "pre-";
    const HASH_TAG_LEN: usize = 8;

    let iso = crate::init::iso_ms_utc(now() as i64);
    // ISO ms UTC: YYYY-MM-DDTHH:MM:SS.mmmZ → [5..7] MM, [8..10] DD.
    let stamp = format!("{}{}", &iso[5..7], &iso[8..10]);
    let sanitized: String = basis
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let full_base = format!("{PREFIX}{sanitized}-{stamp}");
    let short_base_cell = std::cell::OnceCell::new();
    let short_base = || -> &str {
        short_base_cell
            .get_or_init(|| {
                let max_suffix_len = format!("-{}", REWIND_CONFIRM_LIMIT - 1).len();
                let max_basis_len =
                    MAX_HEAD_NAME_LEN - PREFIX.len() - 1 - stamp.len() - max_suffix_len;
                let hash = sha256_hex(basis.as_bytes());
                let tag = &hash[..HASH_TAG_LEN];
                let keep = (max_basis_len - 1 - HASH_TAG_LEN).min(sanitized.len());
                let prefix = sanitized[..keep].trim_end_matches('/');
                let basis_part = if prefix.is_empty() {
                    tag.to_string()
                } else {
                    format!("{prefix}-{tag}")
                };
                format!("{PREFIX}{basis_part}-{stamp}")
            })
            .as_str()
    };

    let first = if full_base.len() <= MAX_HEAD_NAME_LEN {
        full_base.as_str()
    } else {
        short_base()
    };
    if !heads.exists(first)? {
        return Ok(first.to_string());
    }
    // The refusal names the base the LAST candidate used: for a basis whose
    // first name fits unhashed but whose higher suffixes do not, that is the
    // hashed base, not the one the first candidate used.
    let mut error_base = first.to_string();
    // for (counter = 2; counter < 1000; counter++).
    for counter in 2..REWIND_CONFIRM_LIMIT {
        let suffix = format!("-{counter}");
        let base_for_suffix = if full_base.len() + suffix.len() <= MAX_HEAD_NAME_LEN {
            full_base.as_str()
        } else {
            short_base()
        };
        let candidate = format!("{base_for_suffix}{suffix}");
        if !heads.exists(&candidate)? {
            return Ok(candidate);
        }
        error_base = base_for_suffix.to_string();
    }
    Err(refusal(
        "head/name-exhausted",
        format!("cannot derive a free rescue head name from {error_base}"),
        JsonObject::from([("base", JsonValue::from(error_base))]),
    ))
}

/// `from-<short serial>-<date>` with the same `-N` exhaustion law as
/// [`rescue_head_name`] (`defaultForkName`, :250–260).
pub(crate) fn default_fork_name<F: VerbClock>(
    heads: &Heads<'_>,
    records: &RecordStoreReader,
    checkpoint_id: &str,
    now: F,
) -> Result<String, CheckpointError> {
    // `default_fork_name` performs its own record read before probing
    // names; fork reads the record again afterward. The repetition is
    // observable refusal ordering and therefore intentional.
    let id = checkpoint_format::RecordId::new(checkpoint_id.to_string())?;
    let record = records.read(&id).map_err(flatten)?;
    let short_serial = record.short_serial().unwrap_or_default();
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
/// risk (`#displacedTip`):
///
/// 1. needs `previous_checkpoint_id` (a moved head) that is not the tip's
///    own parent (an ordinary save), or nothing is displaced;
/// 2. the O(1) ORDER test: a FORWARD save leaves `previous` OLDER than the
///    tip; only a REWIND leaves `previous` NEWER (string compare of the two
///    record timestamps, exactly the ECMAScript `<=`);
/// 3. THEN the bounded ancestry walk confirms the rewind
///    (limit [`REWIND_CONFIRM_LIMIT`]);
/// 4. NOTHING IS DISPLACED IF SOMETHING STILL NAMES THE TIP — the clone
///    case: another head AT the previous tip, or reaching it by ancestry,
///    means no rescue and no loss.
///
/// A damaged record can hide the answer to 2, 3 or 4. It must not stop the
/// save, and "cannot tell" is never "nothing is lost": the previous tip is
/// then taken for displaced and gets a head of its own.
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
    let Some(here) = here.record else {
        return Ok(None);
    };
    let parents = here.value().get("parents").and_then(JsonValue::as_array);
    if parents.is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(previous))) {
        return Ok(None);
    }
    match records.read_if_present(&previous_id) {
        Err(error) if error.is_damaged_record() => {}
        there => {
            let Some(there) = there.map_err(flatten)?.record else {
                return Ok(None);
            };
            // A parent is older than its child. Only a rewind leaves
            // `previous` NEWER.
            if there.ts().unwrap_or("") <= here.ts().unwrap_or("") {
                return Ok(None);
            }
            if on_line(records, previous, tip)? == Some(false) {
                return Ok(None);
            }
        }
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
        if on_line(records, other_tip, previous)? == Some(true) {
            return Ok(None);
        }
    }
    Ok(Some(previous.to_string()))
}

/// Whether the line that ends at `tip` has `id` on it. `None` when a damaged
/// record cuts the line before `id` was met.
fn on_line(
    records: &RecordStoreReader,
    tip: &str,
    id: &str,
) -> Result<Option<bool>, CheckpointError> {
    let (line, damage) = records
        .traverse_to_damage(tip, Some(REWIND_CONFIRM_LIMIT))
        .map_err(flatten)?;
    let found = line.entries.iter().any(|entry| entry.id.as_str() == id);
    Ok(if found || damage.is_none() {
        Some(found)
    } else {
        None
    })
}

// ---------------------------------------------------------------------------
// fork
// ---------------------------------------------------------------------------
