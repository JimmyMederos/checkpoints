//! What a refused save says when the head's own checkpoint cannot be read.

use checkpoint_format::{CheckpointError, JsonValue, RecordId};
use checkpoint_history::error::Error;
use checkpoint_history::heads::{CurrentHead, HeadStoreReader};
use checkpoint_history::records::RecordStoreReader;

/// The checkpoint `name` is at is damaged or gone, so a save onto it has no
/// parent to name. Starting a new line there without saying so would cut the
/// history silently; the save refuses instead, and this adds the commands
/// that save the files now and keep what can still be read. Any other error
/// is returned as it came.
pub fn unreadable_tip(
    heads: &HeadStoreReader,
    records: &RecordStoreReader,
    name: &str,
    error: Error,
) -> CheckpointError {
    let absent = matches!(&error, Error::Checkpoint(e) if e.code == "record/missing");
    if !absent && !error.is_damaged_record() {
        return crate::record::flatten(error);
    }
    let current = matches!(
        heads.current(),
        Ok(CurrentHead::Name(JsonValue::Str(current))) if current == name
    );
    // The checkpoint the head was at before: on a head that was only saved
    // onto, the damaged one's parent.
    let before = heads
        .read(name)
        .ok()
        .and_then(|head| {
            let id = head.as_object()?.get("previous_checkpoint_id")?.as_str()?;
            RecordId::new(id).ok()
        })
        .filter(|id| records.read(id).is_ok());
    let way_out = match (before, current) {
        (Some(id), true) => format!(
            "To save your files now, go on from the checkpoint before it: `ckpt fork {id} --yes \
             --load`, then `ckpt save`. Your files are not touched, and \"{name}\" stays as it is"
        ),
        (Some(id), false) => format!(
            "To save the files now, in the project directory: name the checkpoint before it (`ckpt fork {id} --yes`, which \
             keeps the older history), remove the damaged head (`ckpt delete {name}`), and \
             save again: \"{name}\" then starts anew"
        ),
        (None, _) => format!(
            "To save the files now, in the project directory: remove the damaged head \
             (`ckpt delete {name} --force`) and save again: \"{name}\" then starts anew. Before that, `ckpt ids` lists the \
             checkpoints that can still be read, and `ckpt fork <id> --yes` keeps one and the \
             history before it"
        ),
    };
    let mut error = crate::record::flatten(error);
    error.message = format!(
        "{}. Nothing was saved: a save onto head \"{name}\" has to name this checkpoint as its \
         parent, and it cannot be read. If you have a copy of the store, put the record back \
         from it. {way_out}",
        error.message
    );
    error
}
