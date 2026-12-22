//! Reading a files lane whose list is stored in parts (codec 2). The bytes
//! and the rules are `checkpoint_format::files_list`'s; this is where the
//! parts come from. Most readers want [`crate::lanes::read_manifest`], which
//! joins the list. The ones that go over a whole history use [`list_walk`],
//! to read what its checkpoints share once.

use checkpoint_cas::BlobReader;
use checkpoint_format::files_list::{Covers, KnownParts, List, ListVisit, ListWalk, PartRef};
use checkpoint_format::{CheckpointError, ContentHash, JsonObject, JsonValue};

use crate::error::{refusal, Error};

/// What a lane's manifest itself holds.
#[derive(Debug, Clone)]
pub struct OpenLane {
    /// The decoded payload. `entries` is empty where `list` is there.
    pub payload: JsonValue,
    /// The file list, its parts not read yet: a files lane of codec 2.
    pub list: Option<List>,
}

impl OpenLane {
    /// Take the list out of a files payload of codec 2 and leave the payload
    /// that codec 1 has, without its rows.
    pub(crate) fn split(payload: Option<JsonValue>) -> Result<(JsonValue, List), Error> {
        let mut payload = payload.and_then(JsonValue::into_object).unwrap_or_default();
        if payload.contains_key("entries") {
            return Err(refusal(
                "files/unknown-part",
                "a file list of codec 2 has no \"entries\"",
                JsonObject::new(),
            ));
        }
        let list = List::take_from(&mut payload)?;
        payload.set("entries", JsonValue::Array(Vec::new()));
        Ok((JsonValue::Object(payload), list))
    }

    /// The payload with every row in it, whatever codec it was stored in.
    pub fn join(self, blobs: &BlobReader) -> Result<JsonValue, Error> {
        let Some(list) = self.list else {
            return Ok(self.payload);
        };
        let mut rows = Rows(Vec::new());
        ListWalk::new(|part: &ContentHash| blobs.read_bytes(part)).walk(list, &mut rows)?;
        let mut payload = self.payload.into_object().unwrap_or_default();
        payload.set("entries", JsonValue::Array(rows.0));
        Ok(JsonValue::Object(payload))
    }
}

struct Rows(Vec<JsonValue>);

impl ListVisit<CheckpointError> for Rows {
    fn files(&mut self, rows: Vec<JsonValue>) -> Result<(), CheckpointError> {
        self.0.extend(rows);
        Ok(())
    }
    fn broken(
        &mut self,
        part: &PartRef,
        covers: &Covers,
        error: CheckpointError,
    ) -> Result<(), CheckpointError> {
        Err(covers.name(part, error))
    }
}

/// The content a row names. A link names none.
pub fn file_hash(row: &JsonValue) -> Option<&str> {
    let row = row.as_object()?;
    let text = |key| row.get(key).and_then(JsonValue::as_str);
    text("hash").filter(|_| text("kind") == Some("file"))
}

/// A walk over the lists of many checkpoints. A part that several of them
/// have is read, and told, once.
pub fn list_walk<'a>(
    blobs: &'a BlobReader,
    known: &'a mut KnownParts,
) -> ListWalk<'a, impl FnMut(&ContentHash) -> Result<Vec<u8>, CheckpointError> + 'a> {
    ListWalk::over_many(|part: &ContentHash| blobs.read_bytes(part), known)
}
