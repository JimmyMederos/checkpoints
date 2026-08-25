//! Gate-3 verb orchestration — fork / delete-head / overwrite (G3-OPS lane,
//! GATE3-INTERFACES.md §Verbs pins). The full `checkpoint` verb lives in
//! [`crate::save`] and consumes this module's shared helpers.
//!
//! Ported law (`packages/checkpoint-engine/src/store.mjs`):
//!
//! - **fork** (:250–308): a new NAMED head at a chosen checkpoint; zero bytes
//!   copied, nothing moved. Gate-3 pin rules this slice CEREMONY-FREE (the
//!   JS ceremony + provenance capture are reported divergences below).
//!   Refuses `head/bad-name`, `head/exists`, and the `record/missing`
//!   family for an unknown at-record.
//! - **deleteHead** (:317–346): guards IN ORDER `head/delete-current`,
//!   `head/delete-promoted`, `head/delete-last` BEFORE any removal; then a
//!   plain force-rm through [`HeadStore::delete`]; the verbs journal around
//!   it, never the head store.
//! - **overwriteHead** (:541–597): the §1a heavy verb. Ceremony FIRST — it
//!   refuses `ceremony/confirmation-required` carrying the consequence until
//!   confirmed; the sentence is machine-stable prose ported word-for-word.
//!   Two head effects (rescue mint, then the move), each with its own seam.
//!
//! Snapshots over operations: every journal entry carries
//! [`head_state`] inverse/forward rows (`{heads: {name: full-head-json |
//! null}, current}`) so undo/redo apply STATE, never hand-written ops
//! (store.mjs:826–849).
//!
//! # Divergences from the frozen JS (classified, reported to conductor)
//!
//! - **record-only targets**: JS `resolve()` prefers a HEAD named like the
//!   reference before falling back to records. The Gate-3 pins scope these
//!   verbs to at-RECORD resolution ([`RecordStoreReader::resolve`]); the
//!   composite resolver is a later-lane surface.
//! - **ceremony/provenance**: fork's `#ceremony` and both heavy verbs'
//!   `captureProvenance` notices are not in the Gate-3 slice (provenance is
//!   unwired); the overwrite ceremony ITSELF is wired exactly.
//! - **fork `loadAfter`**: spelled `set_current` here; only that flag's
//!   window (`fork:head-created-current-unmoved`) exists, per the pin.
//! - **delete receipt**: JS carries `freed_bytes_after_retention` from the
//!   reachability walk (`headStorage`) — GC-lane scope; carried as `null`.
//!
//! # Crash seams fired here (names REPORTED to conductor for registration)
//!
//! `seam.rs` is another lane's file, so the verb-scoped names are declared
//! in [`VERB_CRASH_POINTS`] and fired through [`crash_point`], which
//! DELEGATES to [`crate::seam::crash_point`] once the conductor registers a
//! name there (one authority per registered name), and otherwise runs the
//! identical protocol locally:
//! - `rewound-save:rescue-created-head-unmoved` (checkpoint's rescue window)
//! - `save:head-moved-journal-unwritten`
//! - `fork:head-created-current-unmoved`
//! - `fork:head-created-journal-unwritten`
//! - `delete:head-removed-journal-unwritten`
//! - `overwrite:rescue-created-head-unmoved`
//! - `overwrite:head-moved-journal-unwritten`
//!
//! No seam fires inside undo/redo application windows (JS parity; TRAVEL
//! lane's concern): every seam here is verb-scoped.

use std::io::Write;

use checkpoint_format::error::refusal;
use checkpoint_format::heads::{assert_tip_unmoved, head_filename};
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::records::{EntryState, RecordStoreReader};

use crate::heads::{CreateOptions, HeadStore, MoveOptions};
use crate::journal::CommandJournal;
use crate::lock::with_lock;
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

type Heads<'a> = HeadStore<'a>;

fn heads_store<'a, F: VerbClock>(publisher: &'a Publisher, now: F) -> Heads<'a> {
    HeadStore::new(publisher).with_now_epoch_ms(now)
}

fn heads_reader(publisher: &Publisher) -> HeadStoreReader {
    HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    )
}

fn records_reader(publisher: &Publisher) -> RecordStoreReader {
    RecordStoreReader::new(&publisher.paths().records_dir)
}

fn journal(root: &std::path::Path, now: impl Fn() -> u64 + Send + 'static) -> CommandJournal {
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

/// Arguments of [`fork`]: the at-record reference (full id or short serial),
/// an optional explicit new head name (absent → [`default_fork_name`]), and
/// whether the new head also becomes current (the JS `loadAfter`; only that
/// flag opens the `fork:head-created-current-unmoved` window).
pub struct ForkArgs<'a> {
    pub at_record: &'a str,
    pub new_name: Option<&'a str>,
    pub set_current: bool,
    /// Fork is a HEAVY verb in the frozen engine (`#ceremony("fork", …)`,
    /// store.mjs:280–287): unconfirmed forks refuse
    /// `ceremony/confirmation-required` carrying the consequence. The
    /// capture_notices slot stays empty until ENV provenance is wired
    /// (documented gap).
    pub confirm: bool,
}

/// What [`fork`] hands back: the created head, the resolved at-id, whether
/// the head became current, and how the name was chosen.
#[derive(Debug, Clone)]
pub struct ForkReceipt {
    pub head: JsonObject,
    pub at_id: String,
    pub loaded: bool,
    pub named: &'static str,
    pub notices: Vec<JsonObject>,
}

/// `fork` (:250–308, WITH ceremony — D2 correction: the Gate-3 pin claimed
/// ceremony-free, but store.mjs:279–287 runs `#ceremony("fork", confirm, …)`
/// with its own sentence; the oracle wins per the stale-doc rule): create a head AT a
/// record without moving anything. Every effect wraps in the real store
/// lock under command name `"fork"`.
pub fn fork<F: VerbClock>(
    publisher: &Publisher,
    now: F,
    args: &ForkArgs<'_>,
) -> Result<ForkReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_lock(&root, "fork", |lock| {
        // Pause seam: lock HELD, head NOT yet created — the window in which
        // every other racer must observe `lock/held` (G3-CONF-C pins the
        // lock-loss path here). Inert without both arming env vars.
        crate::seam::pause_point("fork:under-lock-pre-create");
        let heads = heads_store(publisher, now.clone());
        let heads_r = heads_reader(publisher);
        let records = records_reader(publisher);

        // assertHeadName(newHeadName) when explicit (store.mjs:269).
        if let Some(explicit) = args.new_name {
            head_filename(explicit)?;
        }

        // Unknown record refuses the record/missing family BEFORE anything.
        let from_id = records.resolve(args.at_record).map_err(flatten)?;
        let record = records.read(&from_id).map_err(flatten)?;
        let short_serial = record.short_serial().unwrap_or_default();

        let name = match args.new_name {
            Some(explicit) => explicit.to_string(),
            None => default_fork_name(&heads, short_serial, now.clone())?,
        };

        // #ceremony("fork", confirm, …) — store.mjs:279–287. The sentence is
        // machine-stable prose, ported word-for-word (the loadAfter clause
        // attaches only when this fork will become current).
        if !args.confirm {
            let load_clause = if args.set_current {
                format!("; you will be playing \"{name}\"")
            } else {
                String::new()
            };
            return Err(refusal(
                "ceremony/confirmation-required",
                format!(
                    "Forking {short_serial}: a new save file \"{name}\" starts at \
                     {short_serial}. Nothing is overwritten and zero bytes are copied\
                     {load_clause}."
                ),
                JsonObject::from([
                    ("verb", JsonValue::from("fork")),
                    ("head", JsonValue::from(name.as_str())),
                    ("at", JsonValue::from(short_serial)),
                    ("destructive", JsonValue::Bool(false)),
                    (
                        "confirm_with",
                        JsonValue::from("confirm: true (CLI: --yes)"),
                    ),
                ]),
            ));
        }

        let before = head_state(&heads_r, &heads, &[&name])?;
        let head = heads.create(
            &name,
            from_id.as_str(),
            &CreateOptions {
                promoted: false,
                forked_from: Some(from_id.as_str()),
            },
        )?;

        // With --load this window is real: the fork is minted but `current`
        // still names the old head (store.mjs:290–293).
        if args.set_current {
            crash_point("fork:head-created-current-unmoved");
            heads.set_current(&name)?;
        }

        // Head effects done, journal not yet written (store.mjs:294–298).
        crash_point("fork:head-created-journal-unwritten");

        // Summary: `from.head ?? record.short_serial`; record-only targets
        // always take the serial (divergence note, module doc).
        append_command(
            &journal(&root, now.clone()),
            "fork",
            format!("fork of {short_serial} into \"{name}\""),
            before,
            head_state(&heads_r, &heads, &[&name])?,
        )?;

        Ok(ForkReceipt {
            head,
            at_id: from_id.as_str().to_string(),
            loaded: args.set_current,
            named: if args.new_name.is_none() {
                "default"
            } else {
                "explicit"
            },
            notices: lock_notice_rows(lock),
        })
    })
}

// ---------------------------------------------------------------------------
// delete_head
// ---------------------------------------------------------------------------

/// What [`delete_head`] hands back.
#[derive(Debug, Clone)]
pub struct DeleteReceipt {
    /// The deleted head object as it stood (the force-rm read-back).
    pub deleted: JsonObject,
    /// Reachability-lane scope (see module doc divergence note): always
    /// [`JsonValue::Null`] until the collector lands.
    pub freed_bytes_after_retention: JsonValue,
    pub safety_net: &'static str,
    pub notices: Vec<JsonObject>,
}

/// `deleteHead` (:317–346). Guards run IN ORDER before any removal:
/// `head/delete-current`, `head/delete-promoted`, `head/delete-last` —
/// unless `force`. Then a plain removal, the seam, and the journal entry
/// whose INVERSE snapshot recreates the head on undo.
pub fn delete_head<F: VerbClock>(
    publisher: &Publisher,
    now: F,
    name: &str,
    force: bool,
) -> Result<DeleteReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_lock(&root, "delete-head", |lock| {
        let heads = heads_store(publisher, now.clone());
        let heads_r = heads_reader(publisher);

        // The read comes FIRST: an absent name propagates head/missing
        // before any guard speaks (store.mjs:319).
        let head_value = heads_r.read(name).map_err(flatten)?;
        let head = head_value.as_object().cloned().ok_or_else(|| {
            refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::new(),
            )
        })?;
        let current = heads.current()?;
        let all = heads_r.list().map_err(flatten)?;

        // MUTANT ANALOG: head-delete-guards-off — order is pinned.
        if Some(name) == current.as_deref() && !force {
            return Err(refusal(
                "head/delete-current",
                format!("{name} is the head you are on; load another head first (or pass force)"),
                JsonObject::from([
                    ("name", JsonValue::from(name)),
                    (
                        "current",
                        current
                            .as_deref()
                            .map(JsonValue::from)
                            .unwrap_or(JsonValue::Null),
                    ),
                ]),
            ));
        }
        let promoted = matches!(head.get("promoted"), Some(&JsonValue::Bool(true)));
        if promoted && !force {
            return Err(refusal(
                "head/delete-promoted",
                format!("{name} is promoted (a pinned GC root); pass force to delete it anyway"),
                JsonObject::from([("name", JsonValue::from(name))]),
            ));
        }
        if all.len() == 1 && !force {
            return Err(refusal(
                "head/delete-last",
                format!(
                    "{name} is the only head; deleting it would leave the store with no named line"
                ),
                JsonObject::new(),
            ));
        }

        let before = head_state(&heads_r, &heads, &[name])?;
        let deleted = heads.delete(name)?;

        crash_point("delete:head-removed-journal-unwritten");

        append_command(
            &journal(&root, now.clone()),
            "delete",
            format!("delete of head \"{name}\""),
            before,
            head_state(&heads_r, &heads, &[name])?,
        )?;

        Ok(DeleteReceipt {
            deleted,
            freed_bytes_after_retention: JsonValue::Null,
            safety_net: "the checkpoints this head reached remain on disk and reachable by id \
                         until retention collects them",
            notices: lock_notice_rows(lock),
        })
    })
}

// ---------------------------------------------------------------------------
// overwrite_head
// ---------------------------------------------------------------------------

/// Arguments of [`overwrite_head`]. `reason` rides the head move
/// (default `"overwrite"`).
pub struct OverwriteArgs<'a> {
    pub name: &'a str,
    pub target_record: &'a str,
    pub confirm: bool,
    pub reason: &'a str,
}

impl<'a> OverwriteArgs<'a> {
    pub fn new(name: &'a str, target_record: &'a str, confirm: bool) -> Self {
        OverwriteArgs {
            name,
            target_record,
            confirm,
            reason: "overwrite",
        }
    }
}

/// What [`overwrite_head`] hands back (JS :595 shape, `from` collapsed to
/// the resolved id — divergence note, module doc).
#[derive(Debug, Clone)]
pub struct OverwriteReceipt {
    pub head: JsonObject,
    pub from_id: String,
    pub previous_checkpoint_id: String,
    pub rescue_head: JsonObject,
    pub notices: Vec<JsonObject>,
}

/// `overwriteHead` (:541–597): re-point a head at another line's tip. The
/// old line stays reachable via a NEWLY MINTED rescue head, created BEFORE
/// the move. Ceremony FIRST: unconfirmed calls refuse
/// `ceremony/confirmation-required` carrying the full consequence — nothing
/// has been touched at that point.
pub fn overwrite_head<F: VerbClock>(
    publisher: &Publisher,
    now: F,
    args: &OverwriteArgs<'_>,
) -> Result<OverwriteReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_lock(&root, "overwrite", |lock| {
        let heads = heads_store(publisher, now.clone());
        let heads_r = heads_reader(publisher);
        let records = records_reader(publisher);

        let from_id = records.resolve(args.target_record).map_err(flatten)?;
        let incoming = records.read(&from_id).map_err(flatten)?;
        let incoming_serial = incoming.short_serial().unwrap_or_default();

        // head/missing propagates before anything else about the move.
        let before_value = heads_r.read(args.name).map_err(flatten)?;
        let before_head = before_value.as_object().cloned().ok_or_else(|| {
            refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::new(),
            )
        })?;
        let losing_tip = before_head
            .get("checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();

        let losing = records
            .traverse(&losing_tip, Some(REWIND_CONFIRM_LIMIT))
            .map_err(flatten)?;
        // Record-only targets: basis falls to the overwritten head's own
        // name (`from.head ?? name`, :552).
        let rescue = rescue_head_name(&heads, args.name, now.clone())?;
        let preserved = losing.entries.len();

        // §1a ceremony (store.mjs:122–131, 566–578): the SENTENCE is
        // machine-stable prose, word-for-word from the JS.
        let plural = if preserved == 1 { "" } else { "s" };
        let sentence = format!(
            "Overwriting {}: the current line's {} checkpoint{} stay reachable via fork \"{}\", \
             kept until you delete that head. {} will point at {}.",
            args.name, preserved, plural, rescue, args.name, incoming_serial
        );
        if !args.confirm {
            let mut consequence = JsonObject::new();
            consequence.set("verb", JsonValue::from("overwrite"));
            consequence.set("sentence", JsonValue::from(sentence.as_str()));
            consequence.set("head", JsonValue::from(args.name));
            consequence.set("losing_tip", JsonValue::from(losing_tip.as_str()));
            consequence.set("rescue_head", JsonValue::from(rescue.as_str()));
            consequence.set("checkpoints_preserved", JsonValue::Int(preserved as i64));
            consequence.set("destructive", JsonValue::Bool(true));
            let mut detail = JsonObject::new();
            detail.set("verb", JsonValue::from("overwrite"));
            detail.set("consequence", JsonValue::Object(consequence));
            return Err(refusal("ceremony/confirmation-required", sentence, detail));
        }

        // TWO head effects; the snapshot carries BOTH (store.mjs:582–584).
        let before_state = head_state(&heads_r, &heads, &[args.name, &rescue])?;
        let rescue_head = heads.create(
            &rescue,
            &losing_tip,
            &CreateOptions {
                promoted: false,
                forked_from: Some(args.name),
            },
        )?;

        crash_point("overwrite:rescue-created-head-unmoved");

        let head = heads.move_head(
            args.name,
            from_id.as_str(),
            &MoveOptions {
                reason: args.reason,
            },
        )?;

        crash_point("overwrite:head-moved-journal-unwritten");

        append_command(
            &journal(&root, now.clone()),
            "overwrite",
            format!("overwrite of {}", args.name),
            before_state,
            head_state(&heads_r, &heads, &[args.name, &rescue])?,
        )?;

        Ok(OverwriteReceipt {
            head,
            from_id: from_id.as_str().to_string(),
            previous_checkpoint_id: losing_tip,
            rescue_head,
            notices: lock_notice_rows(lock),
        })
    })
}

// ---------------------------------------------------------------------------
// load_head
// ---------------------------------------------------------------------------

/// Arguments of [`load_head`] (`store.mjs:675`): the head name, the tip the
/// caller saw when picking (the §1a stable-identity pin — absent/empty means
/// skip the check), and the ceremony confirmation.
pub struct LoadArgs<'a> {
    pub name: &'a str,
    pub expect_tip: Option<&'a str>,
    pub confirm: bool,
}

/// What [`load_head`] hands back (JS :721 receipt shape). `notices` stays
/// empty this wave: capture provenance is unwired (module doc divergence
/// note); only held-lock notices ride here.
#[derive(Debug, Clone)]
pub struct LoadReceipt {
    pub head: JsonObject,
    pub name: String,
    pub current: String,
    pub previous: Option<String>,
    pub notices: Vec<JsonObject>,
}

/// `load` (:663–723): the third navigation verb — THIS MOVES THE POINTER AND
/// NOTHING ELSE. Under the real store lock (`command: "load"`): read the
/// head (`head/missing` propagates), verify an expected tip through the ONE
/// shared spelling ([`assert_tip_unmoved`]), refuse the ceremony until
/// confirmed, then `set_current` and journal the command row. No crash seam:
/// the JS has none inside load (GATE4-WAVE3-PLAN pin).
pub fn load_head<F: VerbClock>(
    publisher: &Publisher,
    now: F,
    args: &LoadArgs<'_>,
) -> Result<LoadReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_lock(&root, "load", |lock| {
        let heads = heads_store(publisher, now.clone());
        let heads_r = heads_reader(publisher);
        let records = records_reader(publisher);

        // head/missing propagates before anything else about the move.
        let head_value = heads_r.read(args.name).map_err(flatten)?;
        let head = head_value.as_object().cloned().ok_or_else(|| {
            refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::new(),
            )
        })?;
        let previous = heads.current()?;

        // STABLE IDENTITY (§1a picker): resolve ONCE, then the shared
        // head/tip-moved refusal naming both ids (:687–697).
        if let Some(expect_tip) = args.expect_tip.filter(|tip| !tip.is_empty()) {
            let expected = records.resolve(expect_tip).map_err(flatten)?;
            let actual = head.get("checkpoint_id").and_then(JsonValue::as_str);
            assert_tip_unmoved(args.name, Some(expected.as_str()), actual)?;
        }

        // The ceremony sentence prints the tip's short serial — or owns up to
        // a pruned tip instead of guessing (:699–706).
        let checkpoint_id = head
            .get("checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        let tip_id = checkpoint_format::RecordId::new(checkpoint_id)?;
        let tip = records.read_if_present(&tip_id).map_err(flatten)?;
        let tip_desc = match (
            &tip.state,
            tip.record.as_ref().and_then(|r| r.short_serial()),
        ) {
            (EntryState::Present, Some(serial)) => serial.to_string(),
            _ => "a pruned tip".to_string(),
        };

        // #ceremony("load", confirm, …) (:704–711): the sentence is
        // machine-stable prose, word-for-word from the JS; the leaving clause
        // attaches only when another line is being left.
        let leaving = match previous.as_deref() {
            Some(prev) if prev != args.name => {
                format!(" (you are leaving \"{prev}\", which keeps its own line)")
            }
            _ => String::new(),
        };
        let sentence = format!(
            "Loading save file \"{}\" at {tip_desc}{leaving}.",
            args.name
        );
        if !args.confirm {
            return Err(refusal(
                "ceremony/confirmation-required",
                sentence.clone(),
                JsonObject::from([
                    ("verb", JsonValue::from("load")),
                    ("sentence", JsonValue::from(sentence.as_str())),
                    ("head", JsonValue::from(args.name)),
                    (
                        "from",
                        previous
                            .as_deref()
                            .map(JsonValue::from)
                            .unwrap_or(JsonValue::Null),
                    ),
                    ("destructive", JsonValue::Bool(false)),
                    (
                        "confirm_with",
                        JsonValue::from("confirm: true (CLI: --yes)"),
                    ),
                ]),
            ));
        }

        // The inverse snapshot exists only when something was left behind
        // (`inverse: previous ? before : null`, :712–720) — so it cannot go
        // through [`append_command`], whose rows always carry objects.
        let before = if previous.is_some() {
            Some(head_state(&heads_r, &heads, &[])?)
        } else {
            None
        };
        heads.set_current(args.name)?;

        let mut entry = JsonObject::new();
        entry.set("kind", JsonValue::from("command"));
        entry.set("command", JsonValue::from("load"));
        entry.set(
            "summary",
            JsonValue::from(format!("load of \"{}\"", args.name)),
        );
        entry.set(
            "inverse",
            match before {
                Some(state) => JsonValue::Object(state),
                None => JsonValue::Null,
            },
        );
        entry.set(
            "forward",
            JsonValue::Object(head_state(&heads_r, &heads, &[])?),
        );
        journal(&root, now.clone()).append(&entry)?;

        Ok(LoadReceipt {
            head,
            name: args.name.to_string(),
            current: args.name.to_string(),
            previous,
            notices: lock_notice_rows(lock),
        })
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use checkpoint_history::journal::JournalReader;

    use super::*;
    use crate::save::{checkpoint, CheckpointArgs};

    /// 2026-08-17T20:53:20.000Z — the shared deterministic clock.
    const FIXED_MS: u64 = 1_787_000_000_000;

    struct Store {
        root: PathBuf,
    }

    impl Store {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-store-load-{label}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&path);
            let root = path.join("store");
            crate::init_store(&root, "proj", "root", || FIXED_MS).unwrap();
            Store { root }
        }

        fn publisher(&self) -> Publisher {
            Publisher::open(&self.root).unwrap()
        }

        fn journal_rows(&self) -> Vec<JsonValue> {
            JournalReader::new(&self.root).scan().unwrap().rows
        }

        fn current_name(&self) -> Option<String> {
            heads_store(&self.publisher(), || FIXED_MS)
                .current()
                .unwrap()
        }

        fn drop(self) {
            let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
        }
    }

    fn payload(tag: &str) -> JsonValue {
        JsonValue::Object(JsonObject::from([(
            "entries",
            JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(format!("{tag}.txt"))),
                ("digest", JsonValue::from("deadbeef")),
            ]))]),
        )]))
    }

    fn save(store: &Store, tag: &str, ts: &str) -> crate::save::CheckpointReceipt {
        checkpoint(
            &store.publisher(),
            "proj",
            "root",
            || FIXED_MS,
            &CheckpointArgs::new(vec![("files".to_string(), payload(tag))], ts),
        )
        .unwrap()
    }

    fn load(
        store: &Store,
        name: &str,
        expect_tip: Option<&str>,
        confirm: bool,
    ) -> Result<LoadReceipt, CheckpointError> {
        load_head(
            &store.publisher(),
            || FIXED_MS,
            &LoadArgs {
                name,
                expect_tip,
                confirm,
            },
        )
    }

    /// main@B after two chained saves, plus a second head "side"@A that IS
    /// current — the shape for loading main back while leaving side. Returns
    /// (store, a_id, b_id, a_serial, b_serial): A is the STALE tip (what a
    /// picker saw before t2), B is where main actually sits.
    fn store_with_side_current(label: &str) -> (Store, String, String, String, String) {
        let store = Store::new(label);
        let first = save(&store, "a", "t1");
        let a = first.record.id().as_str().to_string();
        let a_serial = first.record.short_serial().unwrap().to_string();
        let second = save(&store, "b", "t2");
        let b = second.record.id().as_str().to_string();
        let b_serial = second.record.short_serial().unwrap().to_string();
        fork(
            &store.publisher(),
            || FIXED_MS,
            &ForkArgs {
                at_record: &a,
                new_name: Some("side"),
                set_current: true,
                confirm: true,
            },
        )
        .unwrap();
        (store, a, b, a_serial, b_serial)
    }

    #[test]
    fn unconfirmed_load_refuses_the_ceremony_sentence_with_the_leaving_clause() {
        let (store, _a, _b, a_serial, b_serial) = store_with_side_current("ceremony");

        let err = load(&store, "main", None, false).unwrap_err();
        assert_eq!(err.code, "ceremony/confirmation-required");
        assert_eq!(
            err.message,
            format!(
                "Loading save file \"main\" at {b_serial} (you are leaving \"side\", which \
                 keeps its own line)."
            )
        );
        let detail = &err.detail;
        assert_eq!(detail.get("verb"), Some(&JsonValue::from("load")));
        assert_eq!(detail.get("head"), Some(&JsonValue::from("main")));
        assert_eq!(detail.get("from"), Some(&JsonValue::from("side")));
        assert_eq!(detail.get("destructive"), Some(&JsonValue::Bool(false)));
        assert_eq!(
            detail.get("confirm_with"),
            Some(&JsonValue::from("confirm: true (CLI: --yes)"))
        );

        // The refusal touched nothing: side is still current and no command
        // was journalled beyond the saves + fork.
        assert_eq!(store.current_name().as_deref(), Some("side"));
        assert_eq!(store.journal_rows().len(), 3);

        // Same tip, NO other line being left: the leaving clause drops out.
        let err = load_head(
            &store.publisher(),
            || FIXED_MS,
            &LoadArgs {
                name: "side",
                expect_tip: None,
                confirm: false,
            },
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            format!("Loading save file \"side\" at {a_serial}.")
        );

        store.drop();
    }

    #[test]
    fn confirmed_load_moves_current_and_journals_inverse_forward() {
        let (store, _a, b, _a_serial, _b_serial) = store_with_side_current("happy");

        let receipt = load(&store, "main", None, true).unwrap();
        assert_eq!(receipt.name, "main");
        assert_eq!(receipt.current, "main");
        assert_eq!(receipt.previous.as_deref(), Some("side"));
        assert_eq!(
            receipt.head.get("checkpoint_id"),
            Some(&JsonValue::from(b.as_str()))
        );
        assert_eq!(store.current_name().as_deref(), Some("main"));

        let last = store.journal_rows().pop().unwrap();
        let row = last.as_object().unwrap();
        assert_eq!(row.get("command"), Some(&JsonValue::from("load")));
        assert_eq!(
            row.get("summary"),
            Some(&JsonValue::from("load of \"main\""))
        );
        let inverse = row.get("inverse").unwrap().as_object().unwrap();
        assert_eq!(
            inverse.get("current"),
            Some(&JsonValue::from("side")),
            "the inverse restores the pointer we left"
        );
        let forward = row.get("forward").unwrap().as_object().unwrap();
        assert_eq!(forward.get("current"), Some(&JsonValue::from("main")));

        store.drop();
    }

    #[test]
    fn stale_expect_tip_refuses_tip_moved_without_touching_anything() {
        let (store, a, b, _a_serial, _b_serial) = store_with_side_current("stale-tip");
        let rows_before = store.journal_rows().len();

        // The picker saw A; main has since moved to B. The resolved
        // EXPECTED id rides the refusal beside the ACTUAL one.
        let err = load(&store, "main", Some(&a), false).unwrap_err();
        assert_eq!(err.code, "head/tip-moved");
        assert!(err.message.contains("\"main\" is no longer at "));
        assert_eq!(err.detail.get("head"), Some(&JsonValue::from("main")));
        assert_eq!(
            err.detail.get("expected_tip"),
            Some(&JsonValue::from(a.as_str()))
        );
        assert_eq!(
            err.detail.get("actual_tip"),
            Some(&JsonValue::from(b.as_str()))
        );

        // Nothing moved: side keeps the pointer and nothing was journalled.
        assert_eq!(store.current_name().as_deref(), Some("side"));
        assert_eq!(store.journal_rows().len(), rows_before);

        store.drop();
    }

    #[test]
    fn pruned_tip_says_so_in_the_ceremony_sentence() {
        let (store, _a, b, _a_serial, _b_serial) = store_with_side_current("pruned-tip");
        // main's tip B is thinned away; side still sits at A.
        let record_file = store
            .root
            .join("records")
            .join(&b[..2])
            .join(format!("{b}.json"));
        std::fs::remove_file(&record_file).unwrap();

        let err = load(&store, "main", None, false).unwrap_err();
        assert_eq!(err.code, "ceremony/confirmation-required");
        assert_eq!(
            err.message,
            "Loading save file \"main\" at a pruned tip (you are leaving \"side\", which \
             keeps its own line)."
        );

        store.drop();
    }

    #[test]
    fn unknown_head_refuses_missing() {
        let (store, ..) = store_with_side_current("unknown-head");
        let err = load(&store, "ghost", None, true).unwrap_err();
        assert_eq!(err.code, "head/missing");
        store.drop();
    }
}
