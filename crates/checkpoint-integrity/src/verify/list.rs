//! A file list that is stored in parts (STORE-FORMAT.md §13), as verify sees
//! it: every part is an object like any other, and one that is broken is one
//! finding that names the files it has, not one for each checkpoint.

use std::collections::HashMap;

use checkpoint_format::files_list::{Covers, KnownParts, List, ListVisit, PartRef};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::CheckpointError;
use checkpoint_history::files_lane::{file_hash, list_walk};
use checkpoint_history::store::StoreReader;

use super::evidence::{classify_checkpoint_error, reason_checkpoint, Recorder, Referenced};
use super::OBJECT_BLOB;
use crate::jsval::field;

/// The lists of one store. What its checkpoints share is read once.
#[derive(Default)]
pub(super) struct Lists {
    parts: KnownParts,
    covers: HashMap<String, String>,
}

/// One list, while it is walked.
struct Noted<'a> {
    record: &'a str,
    lane: &'a str,
    read_data: bool,
    covers: &'a mut HashMap<String, String>,
    referenced: &'a mut Referenced,
    recorder: &'a mut Recorder,
}

impl Noted<'_> {
    fn site(&self, role: &str, more: Option<(&str, JsonValue)>) -> JsonObject {
        let mut site = JsonObject::from([
            ("record", JsonValue::from(self.record)),
            ("lane", JsonValue::from(self.lane)),
            ("role", JsonValue::from(role)),
        ]);
        if let Some((key, value)) = more {
            site.set(key, value);
        }
        site
    }

    fn note_part(&mut self, part: &PartRef) {
        let covers = self.covers.get(part.hash.as_str()).cloned();
        let covers = covers.map(|covers| ("covers", JsonValue::from(covers)));
        let site = self.site("list-part", covers);
        self.referenced.note(part.hash.as_str(), site);
    }
}

impl ListVisit<CheckpointError> for Noted<'_> {
    fn files(&mut self, rows: Vec<JsonValue>) -> Result<(), CheckpointError> {
        for row in &rows {
            if let Some(hash) = file_hash(row) {
                let path = field(row, "path").cloned().unwrap_or(JsonValue::Null);
                let site = self.site("content", Some(("path", path)));
                self.referenced.note(hash, site);
            }
        }
        Ok(())
    }

    fn enter(&mut self, part: &PartRef, covers: &Covers) -> Result<(), CheckpointError> {
        let id = part.hash.to_string();
        self.covers.insert(id, covers.to_string());
        self.note_part(part);
        Ok(())
    }

    fn again(&mut self, part: &PartRef, _: &Covers, _: bool) -> Result<(), CheckpointError> {
        self.note_part(part);
        Ok(())
    }

    fn broken(
        &mut self,
        part: &PartRef,
        covers: &Covers,
        error: CheckpointError,
    ) -> Result<(), CheckpointError> {
        // Every object that is referenced is looked for later on, and read
        // unless this is --quick. What that finds is not said twice.
        let found_later = match error.code {
            "cas/missing-object" => true,
            "cas/corrupt-object" | "cas/object-unreadable" => self.read_data,
            _ => false,
        };
        if !found_later {
            let mut row = self.site("list-part", None);
            row.set("q", JsonValue::from("list-part-reads"));
            row.set("kind", JsonValue::from(OBJECT_BLOB));
            row.set("id", JsonValue::from(part.hash.as_str()));
            row.set("covers", JsonValue::from(covers.to_string()));
            row.set("detail", JsonValue::from(reason_checkpoint(&error)));
            self.recorder
                .record(classify_checkpoint_error(&error), row, true);
        }
        Ok(())
    }
}

impl Lists {
    /// Note every object the list of `record` names. An `Err` is about the
    /// payload's own rows.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn note(
        &mut self,
        store: &StoreReader,
        list: List,
        record: &str,
        lane: &str,
        read_data: bool,
        referenced: &mut Referenced,
        recorder: &mut Recorder,
    ) -> Result<(), CheckpointError> {
        let mut noted = Noted {
            record,
            lane,
            read_data,
            covers: &mut self.covers,
            referenced,
            recorder,
        };
        list_walk(&store.blobs, &mut self.parts).walk(list, &mut noted)
    }
}
