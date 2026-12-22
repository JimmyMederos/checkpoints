use checkpoint_format::error::refusal;
use checkpoint_format::heads::head_filename;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::{capture_provenance, Resolution, StoreReader};

use crate::heads::CreateOptions;
use crate::journal::CommandJournal;
use crate::lock::with_history_lock;
use crate::publish::Publisher;
use crate::record::flatten;

use super::mutation::{
    append_command, crash_point, default_fork_name, head_state, heads_store, lock_notice_rows,
    VerbClock,
};

/// Arguments of [`fork`]: the target reference (head, full id, short serial,
/// or the empty string for the current head),
/// an optional explicit new head name (absent → `default_fork_name`), and
/// whether the new head also becomes current (`loadAfter`; only that
/// flag opens the `fork:head-created-current-unmoved` window).
pub struct ForkArgs<'a> {
    pub at_record: &'a str,
    pub new_name: Option<&'a str>,
    pub set_current: bool,
    /// Fork is a HEAVY verb (it has a confirmation ceremony):
    /// unconfirmed forks refuse
    /// `ceremony/confirmation-required` carrying the consequence. The
    /// capture notices are measured before ceremony and returned on success.
    pub confirm: bool,
    /// Stamp the new head as a rescue head (restore/load/take rescue
    /// forks) so GC retention can bound it.
    pub rescue: bool,
}

/// What [`fork`] hands back: the created head, the resolved at-id, whether
/// the head became current, and how the name was chosen.
#[derive(Debug, Clone)]
pub struct ForkReceipt {
    pub head: JsonObject,
    /// The transaction-time composite resolution, before any head effect.
    pub from: Resolution,
    /// Compatibility projection of `from.id`.
    pub at_id: String,
    pub loaded: bool,
    pub named: &'static str,
    pub notices: Vec<JsonObject>,
}

/// `fork`, WITH ceremony: create a head AT a
/// record without moving anything. Every effect wraps in the real store
/// lock under command name `"fork"`.
pub fn fork<F: VerbClock>(
    publisher: &Publisher,
    now: F,
    args: &ForkArgs<'_>,
) -> Result<ForkReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    // An explicit bad name refuses before lock acquisition.
    if let Some(explicit) = args.new_name {
        head_filename(explicit)?;
    }
    with_history_lock(&root, publisher.rooted(), "fork", |lock| {
        // Pause seam: lock HELD, head NOT yet created — the window in which
        // every other racer must observe `lock/held` (this pins the
        // lock-loss path). Inert without both arming env vars.
        crate::seam::pause_point("fork:under-lock-pre-create");
        let heads = heads_store(publisher, now.clone());

        // Composite resolution is deliberately inside the mutation lock:
        // head names win over record serials and cannot go stale before use.
        let reader = StoreReader::from_authority(&root, publisher.rooted())?;
        let heads_r = &reader.heads;
        let records = &reader.records;
        let from = reader
            .resolve((!args.at_record.is_empty()).then_some(args.at_record))
            .map_err(flatten)?;
        let name = match args.new_name {
            Some(explicit) => explicit.to_string(),
            None => default_fork_name(&heads, records, &from.id, now.clone())?,
        };
        let record_id = RecordId::new(from.id.clone())?;
        let record = records.read(&record_id).map_err(flatten)?;
        let short_serial = record.short_serial().unwrap_or_default();
        let subject = from.head.as_deref().unwrap_or(short_serial);
        // current is read here even though the local is otherwise unused;
        // malformed/unreadable current state must precede provenance/ceremony.
        let _previous_current = reader.heads.current().map_err(flatten)?;
        let capture = capture_provenance(&reader, &record).map_err(flatten)?;
        let capture_notices = capture
            .as_object()
            .and_then(|value| value.get("notices"))
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::to_vec)
            .unwrap_or_default();

        // #ceremony("fork", confirm, …). The sentence is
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
                    "Forking {subject}: a new save file \"{name}\" starts at \
                     {short_serial}. Nothing is overwritten and zero bytes are copied\
                     {load_clause}."
                ),
                JsonObject::from([
                    ("verb", JsonValue::from("fork")),
                    (
                        "consequence",
                        JsonValue::Object(JsonObject::from([
                            ("verb", JsonValue::from("fork")),
                            ("sentence", JsonValue::from(format!(
                                "Forking {subject}: a new save file \"{name}\" starts at {short_serial}. Nothing is overwritten and zero bytes are copied{load_clause}."
                            ))),
                            ("head", JsonValue::from(name.as_str())),
                            ("at", JsonValue::from(short_serial)),
                            ("destructive", JsonValue::Bool(false)),
                            ("capture_notices", JsonValue::Array(capture_notices.clone())),
                        ])),
                    ),
                    ("confirm_with", JsonValue::from("confirm: true (CLI: --yes)")),
                ]),
            ));
        }

        let journal = CommandJournal::for_history(publisher, now.clone())?;
        let before = head_state(heads_r, &[&name])?;
        let head = heads.create(
            &name,
            from.id.as_str(),
            &CreateOptions {
                promoted: false,
                forked_from: Some(from.head.as_deref().unwrap_or(from.id.as_str())),
                rescue: args.rescue,
            },
        )?;

        // With --load this window is real: the fork is minted but `current`
        // still names the old head.
        if args.set_current {
            crash_point("fork:head-created-current-unmoved");
            heads.set_current(&name)?;
        }

        // Head effects done, journal not yet written.
        crash_point("fork:head-created-journal-unwritten");

        // Summary: `from.head ?? record.short_serial`.
        let damage = append_command(
            &journal,
            "fork",
            format!("fork of {subject} into \"{name}\""),
            before,
            head_state(heads_r, &[&name])?,
        )?;

        let mut notices = lock_notice_rows(lock);
        notices.extend(damage);
        notices.extend(
            capture_notices
                .into_iter()
                .filter_map(|value| value.as_object().cloned()),
        );
        Ok(ForkReceipt {
            head,
            at_id: from.id.clone(),
            from,
            loaded: args.set_current,
            named: if args.new_name.is_none() {
                "default"
            } else {
                "explicit"
            },
            notices,
        })
    })
}

// ---------------------------------------------------------------------------
// delete_head
// ---------------------------------------------------------------------------
