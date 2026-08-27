use checkpoint_format::error::refusal;
use checkpoint_format::heads::head_filename;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::heads::CreateOptions;
use crate::lock::with_lock;
use crate::publish::Publisher;
use crate::record::flatten;

use super::mutation::{
    append_command, crash_point, default_fork_name, head_state, heads_reader, heads_store, journal,
    lock_notice_rows, records_reader, VerbClock,
};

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
