use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::{Resolution, StoreReader};

use crate::heads::{CreateOptions, MoveOptions};
use crate::journal::CommandJournal;
use crate::lock::with_history_lock;
use crate::publish::Publisher;
use crate::record::flatten;

use super::mutation::{
    append_command, crash_point, head_state, heads_store, lock_notice_rows, rescue_head_name,
    VerbClock, REWIND_CONFIRM_LIMIT,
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

/// What [`overwrite_head`] hands back.
#[derive(Debug, Clone)]
pub struct OverwriteReceipt {
    pub head: JsonObject,
    pub from: Resolution,
    /// Compatibility projection of `from.id`.
    pub from_id: String,
    pub previous_checkpoint_id: String,
    pub rescue_head: JsonObject,
    pub notices: Vec<JsonObject>,
}

/// `overwriteHead`: re-point a head at another line's tip. The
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
    with_history_lock(&root, publisher.rooted(), "overwrite", |lock| {
        let heads = heads_store(publisher, now.clone());

        let reader = StoreReader::from_authority(&root, publisher.rooted())?;
        let heads_r = &reader.heads;
        let records = &reader.records;
        let from = reader.resolve(Some(args.target_record)).map_err(flatten)?;

        // head/missing propagates before anything else about the move.
        let before_value = heads_r.read(args.name).map_err(flatten)?;
        let before_head = before_value.as_object().cloned().ok_or_else(|| {
            refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::new(),
            )
        })?;
        // A head without a real id must not read as an empty history: the
        // rescue head and the journal row would carry the damage on. Nor is a
        // damaged record of its own a line that the rescue head preserves.
        let losing_id = RecordId::from_json_field(before_head.get("checkpoint_id"))?;
        records.read_if_present(&losing_id).map_err(flatten)?;
        let losing_tip = losing_id.to_string();

        // Only counted, so damage in an old record does not refuse here.
        let (losing, _) = records
            .traverse_to_damage(&losing_tip, Some(REWIND_CONFIRM_LIMIT))
            .map_err(flatten)?;
        // Named for the head whose line it PRESERVES, as a save on a rewound
        // head names it: `overwrite side main` keeps side's old tip in
        // `pre-side-*`. (It was named for the incoming head when the target
        // was one, so `heads --all` showed a `pre-main` head holding side.)
        let rescue = rescue_head_name(&heads, args.name, now.clone())?;
        let preserved = losing.entries.len();
        let incoming_id = RecordId::new(from.id.clone())?;
        let incoming = records.read(&incoming_id).map_err(flatten)?;
        let incoming_serial = incoming.short_serial().unwrap_or_default();

        // §1a ceremony: the SENTENCE is
        // machine-stable prose.
        // The head named is the one losing its line, current or not.
        let (plural, verb) = if preserved == 1 {
            ("", "stays")
        } else {
            ("s", "stay")
        };
        let sentence = format!(
            "Overwriting {}: {}'s {} checkpoint{} {} reachable via fork \"{}\", \
             kept until you delete that head. {} will point at {}.",
            args.name, args.name, preserved, plural, verb, rescue, args.name, incoming_serial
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
            detail.set(
                "confirm_with",
                JsonValue::from("confirm: true (CLI: --yes)"),
            );
            return Err(refusal("ceremony/confirmation-required", sentence, detail));
        }

        // TWO head effects; the snapshot carries BOTH.
        let journal = CommandJournal::for_history(publisher, lock, now.clone())?;
        let before_state = head_state(heads_r, &[args.name, &rescue])?;
        let rescue_head = heads.create(
            &rescue,
            &losing_tip,
            &CreateOptions {
                promoted: false,
                forked_from: Some(args.name),
                rescue: true,
            },
        )?;

        crash_point("overwrite:rescue-created-head-unmoved");

        let head = heads.move_head(
            args.name,
            from.id.as_str(),
            &MoveOptions {
                reason: args.reason,
            },
        )?;

        crash_point("overwrite:head-moved-journal-unwritten");

        let damage = append_command(
            &journal,
            "overwrite",
            format!("overwrite of {}", args.name),
            before_state,
            head_state(heads_r, &[args.name, &rescue])?,
        )?;

        let mut notices = lock_notice_rows(lock);
        notices.extend(damage);
        Ok(OverwriteReceipt {
            head,
            from_id: from.id.clone(),
            from,
            previous_checkpoint_id: losing_tip,
            rescue_head,
            notices,
        })
    })
}

// ---------------------------------------------------------------------------
// load_head
// ---------------------------------------------------------------------------
