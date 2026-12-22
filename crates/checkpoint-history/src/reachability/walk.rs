use std::collections::{HashMap, HashSet};

use checkpoint_cas::BlobReader;
use checkpoint_format::files_list::KnownParts;
use checkpoint_format::{ContentHash, JsonObject, JsonValue};

use crate::error::Error;
use crate::js::js_field;
use crate::lanes::{lane_blob_refs, open_lane};
use crate::records::EntryState;

use super::{
    cannot_tell, LenientSide, ObjectKind, ReachableObject, ReachableSet, Root, WalkOutcome,
    WalkStores,
};

mod list;
use list::{mark_list, Stop};

/// An error's `code` as a consumer sees it. A `cas/object-unreadable`
/// refusal is checkpoint-cas's typed stand-in for the raw OS error — the
/// observable `.code` (the errno spelling) rides in its `detail.code`, so
/// read it back out. Every other error's code IS the refusal code,
/// unchanged.
fn js_error_code(err: &Error) -> String {
    if let Error::Checkpoint(e) = err {
        if e.code == "cas/object-unreadable" {
            if let Some(code) = e.detail.get("code").and_then(JsonValue::as_str) {
                return code.to_string();
            }
        }
    }
    err.code_string()
}

#[derive(Default)]
struct Expansion {
    record_at: usize,
    objects: Vec<usize>,
    parents: Vec<String>,
    unwalked: Vec<String>,
}

/// What one root label reached, as positions in [`SharedReads::objects`].
#[derive(Default)]
pub(crate) struct LabelMarks {
    pub(crate) records: HashSet<usize>,
    pub(crate) objects: HashSet<usize>,
    /// The parts of file lists whose content is marked too.
    parts: HashSet<usize>,
}

/// Everything the walk has read: each record, manifest and object size once,
/// however many roots reach it. A walk started with the reads of an earlier
/// one goes on from them. Only a record that was read completely is kept, so
/// a later walk meets a failure where it would have met it alone.
#[derive(Default)]
pub(crate) struct SharedReads {
    pub(crate) objects: Vec<ReachableObject>,
    /// `${kind}:${id}` -> position in `objects` (insertion order lives in
    /// `objects`; the map makes each note O(1), not a scan of everything
    /// marked so far).
    object_index: HashMap<String, usize>,
    expansions: HashMap<String, Expansion>,
    parts: KnownParts,
    /// What each part of a file list names, by position in `objects`.
    /// Marking the part marks these, so an expansion holds the part alone.
    below: HashMap<usize, Vec<usize>>,
}

impl SharedReads {
    /// The position of an object, noted with its size when it is new.
    fn position(
        &mut self,
        kind: ObjectKind,
        id: &str,
        size: impl FnOnce() -> Result<u64, String>,
    ) -> Result<usize, String> {
        let key = format!("{}:{id}", kind.as_str());
        if let Some(&at) = self.object_index.get(&key) {
            return Ok(at);
        }
        let bytes = size()?;
        let at = self.objects.len();
        self.object_index.insert(key, at);
        self.objects.push(ReachableObject {
            kind,
            id: id.to_string(),
            bytes,
            roots: Vec::new(),
        });
        Ok(at)
    }

    /// Mark an object, and what is below it, for one root label. A file of
    /// the project can have the very bytes of a part: that it was marked as
    /// content says nothing about what the part names.
    fn mark(&mut self, at: usize, label: &str, marks: &mut LabelMarks) {
        if marks.objects.insert(at) {
            self.objects[at].roots.push(label.to_string());
        }
        let below = self.below.get(&at).map_or(0, Vec::len);
        if below > 0 && marks.parts.insert(at) {
            for next in 0..below {
                self.mark(self.below[&at][next], label, marks);
            }
        }
    }
}

fn unreadable<T>(kind: ObjectKind, id: &str, code: String) -> WalkOutcome<T> {
    cannot_tell(
        "object-unreadable",
        JsonObject::from([
            ("kind", JsonValue::from(kind.as_str())),
            ("id", JsonValue::from(id)),
            ("code", JsonValue::from(code)),
        ]),
    )
}

/// Size of a blob, keeping the `fs::metadata` spellings: absent
/// reads as `ENOENT`; an unreadable/symlinked object carries the errno
/// spelling (read back out of
/// `cas/object-unreadable`'s detail, as `js_error_code` does).
fn blob_size(blobs: &BlobReader, hash: &ContentHash) -> Result<u64, String> {
    #[cfg(test)]
    crate::counted::note(crate::counted::Read::Size);
    match blobs.size(hash) {
        Ok(len) => Ok(len),
        Err(err) if err.code == "cas/missing-object" => Err("ENOENT".to_string()),
        Err(err) => Err(js_error_code(&Error::Checkpoint(err))),
    }
}

/// What a completed walk marked: by root label, and the records it read.
pub(crate) struct Marked {
    pub(crate) labels: HashMap<String, LabelMarks>,
    records_read: i64,
}

pub(super) fn reachable_objects_with(
    stores: &WalkStores,
    roots: &[Root],
    lenient: Option<&mut LenientSide>,
) -> Result<WalkOutcome<ReachableSet>, Error> {
    let mut reads = SharedReads::default();
    Ok(match walk(stores, roots, lenient, &mut reads)? {
        WalkOutcome::Complete(marked) => WalkOutcome::Complete(ReachableSet {
            objects: reads.objects,
            records: marked.records_read,
            roots: roots.to_vec(),
        }),
        WalkOutcome::CannotTell { reason, detail } => WalkOutcome::CannotTell { reason, detail },
    })
}

pub(crate) fn walk(
    stores: &WalkStores,
    roots: &[Root],
    mut lenient: Option<&mut LenientSide>,
    reads: &mut SharedReads,
) -> Result<WalkOutcome<Marked>, Error> {
    let mut labels = HashMap::<String, LabelMarks>::new();
    let mut record_count: i64 = 0;

    // `sizeOf`: an unreadable object size is never coerced to 0 — it is
    // UNREADABLE as its own fact, which the caller turns into cannot-tell.
    // Sizes come through the contained readers now: record files via
    // the rooted handle's lstat, blobs via `BlobReader::size` (which refuses
    // a symlinked object); neither follows a link out of the store.

    let lenient_blobs = lenient.is_some();
    let missing_is_empty = |size: Result<u64, String>| match size {
        Err(code) if lenient_blobs && code == "ENOENT" => Ok(0),
        size => size,
    };
    // Remember each object position so another root can reuse the expansion.
    macro_rules! note {
        ($kind:expr, $id:expr, $size:expr, $label:expr, $marks:expr, $expansion:expr) => {
            match reads.position($kind, $id, || $size) {
                Ok(at) => {
                    reads.mark(at, &$label, $marks);
                    $expansion.objects.push(at);
                    None
                }
                Err(code) => Some(unreadable::<Marked>($kind, $id, code)),
            }
        };
    }

    // (record id, root label, who named it: a record id or the root label)
    let mut frontier: Vec<(String, String, String)> = Vec::new();
    for root in roots {
        if root.checkpoint_id.is_empty() {
            return Ok(cannot_tell(
                "root-checkpoint-id-malformed",
                JsonObject::from([
                    ("kind", JsonValue::from(root.kind.as_str())),
                    ("name", JsonValue::from(root.name.as_str())),
                    ("checkpoint_id", JsonValue::from("")),
                ]),
            ));
        }
        let label = format!("{}:{}", root.kind.as_str(), root.name);
        frontier.push((root.checkpoint_id.clone(), label.clone(), label));
    }

    while let Some((id, label, referrer)) = frontier.pop() {
        // MUTANT:reach-walk-bounded
        let marks = labels.entry(label.clone()).or_default();
        // Replay in the same DFS order to preserve object order, root order,
        // and the first referrer. The store is only read on first expansion.
        if let Some(expansion) = reads.expansions.remove(&id) {
            if !marks.records.insert(expansion.record_at) {
                reads.expansions.insert(id, expansion);
                continue;
            }
            for &at in &expansion.objects {
                reads.mark(at, &label, marks);
            }
            if let Some(side) = lenient.as_deref_mut() {
                side.unwalked.extend(expansion.unwalked.iter().cloned());
            }
            for parent in &expansion.parents {
                frontier.push((parent.clone(), label.clone(), id.clone()));
            }
            reads.expansions.insert(id, expansion);
            continue;
        }
        // An earlier walk can have noted this record and then failed in it.
        let record_at = reads
            .object_index
            .get(&format!("{}:{id}", ObjectKind::Record.as_str()))
            .copied()
            .unwrap_or(reads.objects.len());
        let mut expansion = Expansion {
            record_at,
            ..Expansion::default()
        };
        marks.records.insert(expansion.record_at);

        // The root's id is UNVALIDATED BY DESIGN (a hand-crafted head can
        // name a non-hex id); the walk hits the `record/bad-id` gate
        // downstream — hence the raw-value read.
        let entry = match stores
            .records
            .read_if_present_value(&JsonValue::from(id.as_str()))
        {
            Ok(entry) => entry,
            Err(err) => {
                // THE REFUSAL IS THE ANSWER.
                return Ok(cannot_tell(
                    "record-unreadable",
                    JsonObject::from([
                        ("id", JsonValue::from(id.as_str())),
                        ("code", JsonValue::from(err.code_string())),
                    ]),
                ));
            }
        };
        // A PRUNED RECORD STOPS THE OLD WALK AND REFUSES THIS ONE.
        if entry.state == EntryState::Pruned || entry.record.is_none() {
            // The lenient walk (verify) records the missing record as a
            // reached object with its referrer and goes on with the rest of
            // the graph; nothing beyond it can be walked.
            if let Some(side) = lenient.as_deref_mut() {
                let key = format!("{}:{}", ObjectKind::Record.as_str(), entry.id.as_str());
                reads.object_index.insert(key.clone(), expansion.record_at);
                reads.objects.push(ReachableObject {
                    kind: ObjectKind::Record,
                    id: entry.id.as_str().to_string(),
                    bytes: 0,
                    roots: vec![label.clone()],
                });
                side.referrers.entry(key).or_insert(referrer);
                // Missing records carry their first label only, while each
                // reaching label contributes its own unwalked diagnostic.
                let gap = format!("what record {} names", entry.id.as_str());
                side.unwalked.push(gap.clone());
                expansion.unwalked.push(gap);
                reads.expansions.insert(id, expansion);
                continue;
            }
            // MUTANT:reach-pruned-ends-the-walk
            return Ok(cannot_tell(
                "record-pruned-or-absent",
                JsonObject::from([("id", JsonValue::from(entry.id.as_str()))]),
            ));
        }
        let record = entry.record.as_ref().expect("checked above");

        let record_id = record.id().as_str().to_string();
        record_count += 1;

        let record_size = stores
            .records
            .byte_size(&record.id())
            .map_err(|err| err.code_string()); // MUTANT:reach-size-swallows-to-zero
        if let Some(failed) = note!(
            ObjectKind::Record,
            &record_id,
            record_size,
            label,
            marks,
            expansion
        ) {
            return Ok(failed);
        }

        let empty_lanes = JsonObject::new();
        let lanes = record.lanes().unwrap_or(&empty_lanes);
        for (lane_name, lane_entry) in lanes.iter() {
            let manifest_hash = js_field(lane_entry, "manifest_hash").and_then(JsonValue::as_str);
            let Some(manifest_hash) = manifest_hash.filter(|h| !h.is_empty()) else {
                return Ok(cannot_tell(
                    "lane-entry-malformed",
                    JsonObject::from([
                        ("id", JsonValue::from(record_id.as_str())),
                        ("lane", JsonValue::from(lane_name)),
                    ]),
                ));
            };
            // The manifest hash is validated BEFORE the
            // note — a `cas/bad-hash` refusal propagates OUT of the
            // walk rather than becoming cannot-tell. The hash gate is
            // `ContentHash::new`; `path_for` itself is infallible past it.
            let manifest_hash = ContentHash::new(manifest_hash)?;
            let manifest_size = blob_size(stores.blobs, &manifest_hash);
            let manifest_missing = matches!(&manifest_size, Err(code) if code == "ENOENT");
            if let Some(side) = lenient.as_deref_mut() {
                side.referrers
                    .entry(format!("blob:{}", manifest_hash.as_str()))
                    .or_insert_with(|| record_id.clone());
            }
            if let Some(failed) = note!(
                ObjectKind::Blob,
                manifest_hash.as_str(),
                missing_is_empty(manifest_size),
                label,
                marks,
                expansion
            ) {
                return Ok(failed);
            }

            // AN UNKNOWN LANE IS AN UNKNOWN GRAPH.
            if !stores.registry.has(lane_name) {
                // MUTANT:reach-unknown-lane-reads-as-no-blobs
                return Ok(cannot_tell(
                    "lane-unknown",
                    JsonObject::from([
                        ("id", JsonValue::from(record_id.as_str())),
                        ("lane", JsonValue::from(lane_name)),
                    ]),
                ));
            }
            // (A `lane-declares-no-blob-refs` branch is unreachable
            // here: the registry carries exactly the three pinned
            // lanes, all of which declare blobRefs.)

            let lane = match open_lane(stores.blobs, stores.registry, record, lane_name) {
                Ok(lane) => lane,
                Err(_) if manifest_missing && lenient.is_some() => {
                    // Listed above as a reached, missing blob; its blob refs
                    // are unknowable.
                    if let Some(side) = lenient.as_deref_mut() {
                        let gap = format!("lane {lane_name} of record {record_id}");
                        side.unwalked.push(gap.clone());
                        expansion.unwalked.push(gap);
                    }
                    continue;
                }
                Err(err) => {
                    return Ok(cannot_tell(
                        "lane-manifest-unreadable",
                        JsonObject::from([
                            ("id", JsonValue::from(record_id.as_str())),
                            ("lane", JsonValue::from(lane_name)),
                            ("code", JsonValue::from(js_error_code(&err))),
                        ]),
                    ));
                }
            };

            if let Some(list) = lane.list {
                match mark_list(
                    reads,
                    stores.blobs,
                    list,
                    &record_id,
                    lenient.as_deref_mut(),
                ) {
                    Ok(told) => {
                        for &at in &told.objects {
                            reads.mark(at, &label, marks);
                        }
                        expansion.objects.extend(told.objects);
                        expansion.unwalked.extend(told.unwalked);
                    }
                    Err(Stop::Unreadable(id, code)) => {
                        return Ok(unreadable(ObjectKind::Blob, &id, code));
                    }
                    Err(Stop::List(err)) => {
                        let mut detail = JsonObject::from([
                            ("id", JsonValue::from(record_id.as_str())),
                            ("lane", JsonValue::from(lane_name)),
                        ]);
                        if let Some(covers) = err.detail.get("covers") {
                            detail.set("covers", covers.clone());
                        }
                        detail.set("code", JsonValue::from(js_error_code(&err.into())));
                        return Ok(cannot_tell("lane-manifest-unreadable", detail));
                    }
                }
                continue;
            }

            let refs = lane_blob_refs(lane_name, &lane.payload)?;
            let Some(refs) = refs else {
                // `null` is the lane saying it could not tell; an empty
                // ARRAY is the lane declaring it stores nothing.
                // MUTANT:reach-null-refs-read-as-empty
                return Ok(cannot_tell(
                    "lane-cannot-enumerate",
                    JsonObject::from([
                        ("id", JsonValue::from(record_id.as_str())),
                        ("lane", JsonValue::from(lane_name)),
                    ]),
                ));
            };
            for hash in refs {
                if hash.is_empty() {
                    // MUTANT:reach-blob-ref-unvalidated (non-string is
                    // unrepresentable in this port's typed blobRefs)
                    return Ok(cannot_tell(
                        "lane-blob-ref-malformed",
                        JsonObject::from([
                            ("id", JsonValue::from(record_id.as_str())),
                            ("lane", JsonValue::from(lane_name)),
                        ]),
                    ));
                }
                let hash = ContentHash::new(hash)?;
                if let Some(failed) = note!(
                    ObjectKind::Blob,
                    hash.as_str(),
                    missing_is_empty(blob_size(stores.blobs, &hash)),
                    label,
                    marks,
                    expansion
                ) {
                    return Ok(failed);
                }
                if let Some(side) = lenient.as_deref_mut() {
                    side.referrers
                        .entry(format!("blob:{}", hash.as_str()))
                        .or_insert_with(|| record_id.clone());
                }
            }
        }

        // EVERY PARENT, NOT parents[0]. AND NO BOUND.
        match record.value().get("parents") {
            Some(JsonValue::Array(parents)) => {
                for (index, parent) in parents.iter().enumerate() {
                    // MUTANT:reach-follows-first-parent-only
                    let Some(parent_id) = parent.as_str().filter(|parent| !parent.is_empty())
                    else {
                        return Ok(cannot_tell(
                            "record-parent-malformed",
                            JsonObject::from([
                                ("id", JsonValue::from(record_id.as_str())),
                                ("index", JsonValue::Int(index as i64)),
                                ("parent", parent.clone()),
                            ]),
                        ));
                    };
                    expansion.parents.push(parent_id.to_string());
                    frontier.push((parent_id.to_string(), label.clone(), record_id.clone()));
                }
            }
            Some(_) => {
                return Ok(cannot_tell(
                    "record-parents-malformed",
                    JsonObject::from([("id", JsonValue::from(record_id.as_str()))]),
                ));
            }
            None => {}
        }
        reads.expansions.insert(id, expansion);
    }

    Ok(WalkOutcome::Complete(Marked {
        labels,
        records_read: record_count,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::counted;
    use crate::reachability::RootKind;
    use crate::test_fixtures::{mint_record, paths_of, temp_store};
    use crate::StoreReader;

    #[test]
    fn shared_history_reads_each_record_once() {
        const RECORDS: usize = 48;
        const ROOTS: usize = 48;
        let root = temp_store("shared-history-reads");
        let paths = paths_of(&root);
        let mut ids: Vec<String> = Vec::new();
        for _ in 0..RECORDS {
            let parents: Vec<&str> = ids.last().map(String::as_str).into_iter().collect();
            let record = mint_record(
                &paths,
                "2026-08-01T00:00:00.000Z",
                &parents,
                JsonObject::new(),
                "shared",
            );
            ids.push(record.id);
        }
        let roots: Vec<_> = (0..ROOTS)
            .map(|index| Root {
                kind: RootKind::Head,
                name: format!("head-{index}"),
                checkpoint_id: ids[RECORDS - 1].clone(),
            })
            .collect();
        let store = StoreReader::new(&root);
        let stores = WalkStores {
            records: &store.records,
            heads: &store.heads,
            journal: &store.journal,
            blobs: &store.blobs,
            registry: &store.registry,
            records_dir: paths.records_dir,
        };
        let (outcome, reads) = counted::during(|| reachable_objects_with(&stores, &roots, None));
        let outcome = outcome.unwrap();
        let reads = reads.records;
        let WalkOutcome::Complete(set) = outcome else {
            panic!("walk must be complete");
        };
        let mut independent_reads = 0;
        for root in &roots {
            let (outcome, reads) = counted::during(|| {
                reachable_objects_with(&stores, std::slice::from_ref(root), None)
            });
            assert!(outcome.unwrap().is_complete());
            independent_reads += reads.records;
        }
        assert_eq!(independent_reads, RECORDS * ROOTS);
        assert_eq!(reads, RECORDS);
        eprintln!("record reads: {independent_reads} independent, {reads} shared");
        let expected_labels: Vec<_> = roots
            .iter()
            .rev()
            .map(|root| format!("head:{}", root.name))
            .collect();
        assert_eq!(set.records, RECORDS as i64);
        assert_eq!(set.roots, roots);
        assert_eq!(
            set.objects
                .iter()
                .map(|object| &object.id)
                .collect::<Vec<_>>(),
            ids.iter().rev().collect::<Vec<_>>(),
        );
        assert!(set
            .objects
            .iter()
            .all(|object| object.roots == expected_labels));
    }
}
