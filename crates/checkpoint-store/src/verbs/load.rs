use checkpoint_format::error::refusal;
use checkpoint_format::heads::assert_tip_unmoved;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::records::EntryState;
use checkpoint_history::{capture_provenance, StoreReader};

use crate::lock::with_lock;
use crate::publish::Publisher;
use crate::record::flatten;

use super::mutation::{head_state, heads_reader, heads_store, journal, records_reader, VerbClock};

/// What became of the files that were there before the load, for the journal
/// row (`files_before`): `undo` names the copy to go back to from it, and from
/// nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesBefore<'a> {
    /// The caller moved no files, or does not say: nothing is recorded.
    Unsaid,
    /// Saved as this rescue (`<head>@<serial>`) before the first one changed.
    Saved(&'a str),
    /// There was nothing to save.
    None,
    /// The load changed no file.
    Untouched,
}

impl FilesBefore<'_> {
    fn to_json(self) -> Option<JsonValue> {
        let (state, rescue) = match self {
            FilesBefore::Unsaid => return None,
            FilesBefore::Saved(rescue) => ("saved", Some(rescue)),
            FilesBefore::None => ("none", None),
            FilesBefore::Untouched => ("untouched", None),
        };
        let mut object = JsonObject::from([("state", JsonValue::from(state))]);
        if let Some(rescue) = rescue {
            object.set("rescue_ref", JsonValue::from(rescue));
        }
        Some(JsonValue::Object(object))
    }
}

/// Arguments of [`load_head`]: the head name, the tip the
/// caller saw when picking (the §1a stable-identity pin — absent/empty means
/// skip the check), and the ceremony confirmation.
pub struct LoadArgs<'a> {
    pub name: &'a str,
    pub expect_tip: Option<&'a str>,
    pub confirm: bool,
    pub files_before: FilesBefore<'a>,
}

/// What [`load_head`] hands back. Notices come only
/// from capture provenance; the load callback does not expose lock
/// reclamation metadata.
#[derive(Debug, Clone)]
pub struct LoadReceipt {
    pub head: JsonObject,
    pub name: String,
    pub current: String,
    pub previous: Option<String>,
    pub notices: Vec<JsonObject>,
}

/// `load`: the third navigation verb — THIS MOVES THE POINTER AND
/// NOTHING ELSE. Under the real store lock (`command: "load"`): read the
/// head (`head/missing` propagates), verify an expected tip through the ONE
/// shared spelling ([`assert_tip_unmoved`]), refuse the ceremony until
/// confirmed, then `set_current` and journal the command row. No crash seam:
/// there is none inside load.
pub fn load_head<F: VerbClock>(
    publisher: &Publisher,
    now: F,
    args: &LoadArgs<'_>,
) -> Result<LoadReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_lock(&root, "load", |_lock| {
        let heads = heads_store(publisher, now.clone());
        let heads_r = heads_reader(publisher);
        let records = records_reader(publisher);

        // head/missing propagates before anything else about the move.
        let head_value = heads_r.read(args.name).map_err(flatten)?;
        let checkpoint_id = RecordId::from_json_field(
            head_value
                .as_object()
                .and_then(|head| head.get("checkpoint_id")),
        )?;
        let head = head_value.as_object().cloned().unwrap_or_default();
        let previous = heads.current()?;

        // STABLE IDENTITY (§1a picker): resolve ONCE, then the shared
        // head/tip-moved refusal naming both ids.
        if let Some(expect_tip) = args.expect_tip.filter(|tip| !tip.is_empty()) {
            let expected = records.resolve(expect_tip).map_err(flatten)?;
            let actual = head.get("checkpoint_id").and_then(JsonValue::as_str);
            assert_tip_unmoved(args.name, Some(expected.as_str()), actual)?;
        }

        // The ceremony sentence prints the tip's short serial — or owns up to
        // a pruned tip instead of guessing.
        let tip = records.read_if_present(&checkpoint_id).map_err(flatten)?;
        let tip_desc = match (
            &tip.state,
            tip.record.as_ref().and_then(|r| r.short_serial()),
        ) {
            (EntryState::Present, Some(serial)) => serial.to_string(),
            _ => "a pruned tip".to_string(),
        };
        let capture = match tip.record.as_ref() {
            Some(record) => {
                capture_provenance(&StoreReader::new(&root), record).map_err(flatten)?
            }
            None => JsonValue::Null,
        };
        let mut notices: Vec<JsonObject> = capture
            .as_object()
            .and_then(|capture| capture.get("notices"))
            .and_then(JsonValue::as_array)
            .unwrap_or(&[])
            .iter()
            .filter_map(JsonValue::as_object)
            .cloned()
            .collect();

        // The load ceremony: the sentence is
        // machine-stable prose; the leaving clause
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
                    (
                        "consequence",
                        JsonValue::Object(JsonObject::from([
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
                                "capture_notices",
                                JsonValue::Array(
                                    notices.iter().cloned().map(JsonValue::Object).collect(),
                                ),
                            ),
                        ])),
                    ),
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
            Some(head_state(&heads_r, &[])?)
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
        entry.set("forward", JsonValue::Object(head_state(&heads_r, &[])?));
        if let Some(files_before) = args.files_before.to_json() {
            entry.set("files_before", files_before);
        }
        notices.extend(journal(&root, now.clone()).append_noting_damage(&entry)?.1);

        Ok(LoadReceipt {
            head,
            name: args.name.to_string(),
            current: args.name.to_string(),
            previous,
            notices,
        })
    })
}

#[cfg(test)]
#[path = "load/tests.rs"]
mod tests;
