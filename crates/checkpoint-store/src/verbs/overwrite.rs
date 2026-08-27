use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::heads::{CreateOptions, MoveOptions};
use crate::lock::with_lock;
use crate::publish::Publisher;
use crate::record::flatten;

use super::mutation::{
    append_command, crash_point, head_state, heads_reader, heads_store, journal, lock_notice_rows,
    records_reader, rescue_head_name, VerbClock, REWIND_CONFIRM_LIMIT,
};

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
