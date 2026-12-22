//! Reading a files lane whose list is stored in parts (codec 2). The bytes
//! and the rules are `checkpoint_format::files_list`'s; this is where the
//! parts come from. Most readers want [`crate::lanes::read_manifest`], which
//! joins the list. The ones that go over a whole history use [`list_walk`],
//! to read what its checkpoints share once.

use checkpoint_cas::BlobReader;
use checkpoint_format::files_list::{Covers, KnownParts, List, ListVisit, ListWalk, PartRef};
use checkpoint_format::{CheckpointError, ContentHash, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::error::budget_exceeded;
use checkpoint_fs::ByteBudget;

use crate::error::Error;
use crate::store_fs::with_override_hint;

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
        let list = List::take_from(&mut payload)?;
        payload.set("entries", JsonValue::Array(Vec::new()));
        Ok((JsonValue::Object(payload), list))
    }

    /// The payload with every row in it, whatever codec it was stored in.
    pub fn join(self, blobs: &BlobReader) -> Result<JsonValue, Error> {
        if self.list.is_none() {
            return Ok(self.payload);
        }
        let mut payload = self.payload.clone().into_object().unwrap_or_default();
        let mut rows = Vec::new();
        self.each_row(blobs, &mut KnownParts::default(), &mut |row| rows.push(row))?;
        payload.set("entries", JsonValue::Array(rows));
        Ok(JsonValue::Object(payload))
    }

    /// Every row of a files lane, but those in parts that are `known`, which
    /// were told from an earlier list.
    pub fn each_row(
        self,
        blobs: &BlobReader,
        known: &mut KnownParts,
        each: &mut dyn FnMut(JsonValue),
    ) -> Result<(), Error> {
        let Some(list) = self.list else {
            let entries = self
                .payload
                .into_object()
                .and_then(|mut payload| payload.remove("entries"));
            if let Some(JsonValue::Array(rows)) = entries {
                rows.into_iter().for_each(each);
            }
            return Ok(());
        };
        // The budget that `checkpoint-recover` has too.
        let budget = BudgetPolicy::from_env()?.apply(ByteBudget::FILES_MANIFEST);
        let fetch = within(budget, |part| blobs.read_bytes(part));
        ListWalk::new(fetch, known).walk(list, &mut EachRow(each))?;
        Ok(())
    }
}

/// `fetch` until the parts of a list, all together, are more than `budget`.
fn within(
    budget: ByteBudget,
    mut fetch: impl FnMut(&ContentHash) -> Result<Vec<u8>, CheckpointError>,
) -> impl FnMut(&ContentHash) -> Result<Vec<u8>, CheckpointError> {
    let mut read = 0_u64;
    move |part| {
        let bytes = fetch(part)?;
        read = read.saturating_add(bytes.len() as u64);
        if read > budget.bytes {
            let over = budget_exceeded("the file list", budget.role, read, budget.bytes);
            return Err(with_override_hint(over));
        }
        Ok(bytes)
    }
}

struct EachRow<'a>(&'a mut dyn FnMut(JsonValue));

impl ListVisit<CheckpointError> for EachRow<'_> {
    fn files(&mut self, rows: Vec<JsonValue>) -> Result<(), CheckpointError> {
        rows.into_iter().for_each(&mut *self.0);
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
    ListWalk::new(|part: &ContentHash| blobs.read_bytes(part), known)
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_format::files_list::write_list;
    use checkpoint_format::{parse_json, sha256_hex, JsonObject};
    use std::collections::HashMap;

    #[test]
    fn the_parts_of_a_list_have_one_budget_together() {
        let row = |at| {
            parse_json(&format!(
                r#"{{"kind":"link","path":"f{at:03}","target":"t"}}"#
            ))
        };
        let rows: Vec<JsonValue> = (0..200).map(|at| row(at).unwrap()).collect();
        let mut stored = HashMap::new();
        let (key, top) = write_list(&rows, &mut |bytes| {
            let hash = ContentHash::new(sha256_hex(bytes))?;
            stored.insert(hash.to_string(), bytes.to_vec());
            Ok(hash)
        })
        .unwrap();
        let list = List::take_from(&mut JsonObject::from([(key, top)])).unwrap();
        let bytes: usize = stored.values().map(Vec::len).sum();
        for (budget, holds) in [(bytes, true), (bytes - 1, false)] {
            let budget = ByteBudget::custom("files-manifest", budget as u64);
            let mut found = 0;
            let mut known = KnownParts::default();
            let fetch = within(budget, |part| Ok(stored[part.as_str()].clone()));
            let walked = ListWalk::new(fetch, &mut known)
                .walk(list.clone(), &mut EachRow(&mut |_| found += 1));
            assert_eq!((walked.is_ok(), found == rows.len()), (holds, holds));
            if let Err(error) = walked {
                assert_eq!(error.code, "fs/budget-exceeded");
                assert!(error.detail.contains_key("override"), "{error:?}");
            }
        }
    }
}
