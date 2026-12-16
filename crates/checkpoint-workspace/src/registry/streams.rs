//! What the record of a reclaim keeps of named data streams (Windows), which
//! no checkpoint holds: those the user was told go with the tree, and how
//! many entries with any were deleted so far, over every run.

use std::collections::BTreeSet;

use checkpoint_format::{JsonObject, JsonValue};

/// See the module's documentation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamRecord {
    /// How many entries carried any when the user was told.
    pub entries: u64,
    /// The same for two looks that saw the same streams on the same paths.
    pub seen: String,
    /// One mark for each stream on its path; `None`: too many to keep.
    pub marks: Option<BTreeSet<u64>>,
    /// Entries deleted with streams. At least so many when `at_least`.
    pub deleted: u64,
    pub at_least: bool,
    /// A run is deleting, and has not said yet what it deleted.
    pub deleting: bool,
}

impl StreamRecord {
    /// Are the streams of `found` the ones the user was told of? While nothing
    /// is deleted they must be the same. Once the delete `began`, some may
    /// have gone, and each that is left must be shown to be one of them.
    pub(crate) fn allows(&self, found: &StreamRecord, began: bool) -> bool {
        if (self.entries, &self.seen) == (found.entries, &found.seen) {
            return true;
        }
        match (&self.marks, &found.marks) {
            (Some(told), Some(found)) => began && found.is_subset(told),
            _ => false,
        }
    }

    /// The user is told of `found` now; what was deleted stays.
    pub(crate) fn tell(&mut self, found: StreamRecord) {
        *self = StreamRecord {
            deleted: self.deleted,
            at_least: self.at_least,
            deleting: self.deleting,
            ..found
        };
    }

    /// A run begins to delete. One before it that never said what it deleted
    /// leaves a count that is no longer exact.
    pub(crate) fn begin(&mut self) {
        self.at_least |= self.deleting;
        self.deleting = true;
    }

    /// The end of a run, which deleted so many; `None`: of one that did not
    /// live to say it.
    pub(crate) fn end(&mut self, deleted: Option<u64>) {
        self.deleted = self.deleted.saturating_add(deleted.unwrap_or(0));
        self.at_least |= self.deleting && deleted.is_none();
        self.deleting = false;
    }

    /// What the record says when the tree is gone; `None`: there were none.
    pub fn sentence(&self) -> Option<String> {
        let entries =
            match (self.deleted, self.at_least) {
                (0, true) => return Some(
                    "entries with named data streams, which no checkpoint holds, may have been \
                     deleted; a run that was interrupted did not say how many"
                        .into(),
                ),
                (0, false) if self.entries == 0 => return None,
                (0, false) => "no entry was".into(),
                (1, false) => "1 entry was".into(),
                (n, false) => format!("{n} entries were"),
                (1, true) => "at least 1 entry was".into(),
                (n, true) => format!("at least {n} entries were"),
            };
        Some(format!(
            "{entries} deleted with named data streams, which no checkpoint holds"
        ))
    }

    pub(super) fn to_json(&self) -> JsonValue {
        let marks = self.marks.as_ref().map_or(JsonValue::Null, |marks| {
            let marks = marks.iter().map(|m| JsonValue::from(format!("{m:016x}")));
            JsonValue::Array(marks.collect())
        });
        JsonValue::Object(JsonObject::from([
            ("entries", super::records::count(self.entries)),
            ("seen", JsonValue::from(self.seen.as_str())),
            ("marks", marks),
            ("deleted", super::records::count(self.deleted)),
            ("at_least", JsonValue::Bool(self.at_least)),
            ("deleting", JsonValue::Bool(self.deleting)),
        ]))
    }

    pub(super) fn from_json(value: &JsonValue) -> Result<StreamRecord, String> {
        let bad = || "reclaim: damaged field `streams`".to_string();
        let o = value.as_object().ok_or_else(bad)?;
        let number = |key| {
            let n = o.get(key).and_then(JsonValue::as_int);
            n.and_then(|n| u64::try_from(n).ok()).ok_or_else(bad)
        };
        let flag = |key| match o.get(key) {
            Some(JsonValue::Bool(value)) => Ok(*value),
            _ => Err(bad()),
        };
        let mark = |mark: &JsonValue| mark.as_str().and_then(|m| u64::from_str_radix(m, 16).ok());
        let marks = match o.get("marks") {
            Some(JsonValue::Null) => None,
            Some(JsonValue::Array(marks)) => Some(
                marks
                    .iter()
                    .map(mark)
                    .collect::<Option<_>>()
                    .ok_or_else(bad)?,
            ),
            _ => return Err(bad()),
        };
        Ok(StreamRecord {
            entries: number("entries")?,
            seen: o
                .get("seen")
                .and_then(JsonValue::as_str)
                .ok_or_else(bad)?
                .to_string(),
            marks,
            deleted: number("deleted")?,
            at_least: flag("at_least")?,
            deleting: flag("deleting")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(marks: &[u64]) -> StreamRecord {
        StreamRecord {
            entries: marks.len() as u64,
            seen: format!("{marks:?}"),
            marks: Some(marks.iter().copied().collect()),
            ..StreamRecord::default()
        }
    }

    #[test]
    fn only_streams_that_were_told_may_be_left() {
        let record = told(&[1, 2, 3]);
        for began in [false, true] {
            assert!(record.allows(&told(&[1, 2, 3]), began));
            assert_eq!(record.allows(&told(&[1, 3]), began), began);
            // One has gone and another came: as many, and fewer.
            assert!(!record.allows(&told(&[1, 2, 4]), began));
            assert!(!record.allows(&told(&[4]), began));
        }
    }

    /// Nothing can be shown then, but a run that stopped for it and told does
    /// not stop the next one, which finds the same.
    #[test]
    fn too_many_to_keep_are_only_ever_the_same_ones() {
        let many = |seen: &str| StreamRecord {
            entries: 5000,
            seen: seen.into(),
            ..StreamRecord::default()
        };
        assert!(many("a").allows(&many("a"), true));
        assert!(!many("a").allows(&many("b"), true));
        assert!(!many("a").allows(&told(&[1]), true));
        assert!(!told(&[1]).allows(&many("a"), true));
        let mut record = many("a");
        record.tell(told(&[1]));
        assert!(record.allows(&told(&[1]), true));
    }

    #[test]
    fn the_count_goes_on_over_every_run_and_says_when_it_is_not_exact() {
        let said = |record: &StreamRecord| record.sentence().unwrap_or_default();
        assert_eq!(told(&[]).sentence(), None);
        let mut record = told(&[1, 2, 3]);
        assert!(said(&record).starts_with("no entry was deleted"));
        record.begin();
        record.end(Some(1));
        assert!(said(&record).starts_with("1 entry was deleted"));
        record.tell(told(&[2, 3]));
        record.begin();
        record.end(Some(1));
        assert!(said(&record).starts_with("2 entries were deleted"));
        // The next one was killed, and the one after it finished.
        record.begin();
        record.begin();
        record.end(Some(1));
        assert!(said(&record).starts_with("at least 3 entries were deleted"));
        assert_eq!((record.deleted, record.deleting), (3, false));

        // Killed when the tree was gone; and when no run had begun.
        let mut record = told(&[1]);
        record.end(None);
        assert!(!record.at_least);
        record.begin();
        record.end(None);
        assert!(record.at_least && said(&record).contains("may have been deleted"));
    }

    #[test]
    fn the_record_keeps_all_of_it() {
        let mut record = told(&[1, u64::MAX]);
        record.begin();
        record.end(Some(7));
        record.begin();
        for record in [record, StreamRecord::default()] {
            let read = StreamRecord::from_json(&record.to_json()).unwrap();
            assert_eq!(read, record);
        }
        assert!(StreamRecord::from_json(&JsonValue::from("3:ab")).is_err());
    }
}

/// The entries of an adopted tree with named data streams, which no checkpoint
/// holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamsFound {
    pub entries: u64,
    /// The first few, with the names of their streams.
    pub sample: Vec<(String, Vec<String>)>,
}
