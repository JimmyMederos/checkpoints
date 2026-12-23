//! Reachability: what the store must keep.
//!
//! ONE WALK, SHARED: the byte columns and the collector ask the same
//! question of the same code. The governing asymmetry: the walk may conclude
//! "reachable" from evidence, and may conclude "unreachable" only from a
//! COMPLETE walk. Anything it could not read, parse, or enumerate makes the
//! whole answer cannot-tell — never a smaller reachable set.
//!
//! Roots (`collect_roots`): `head`, `current-head`, `promoted-pin`,
//! `journal` (BOTH snapshot keys, `inverse` and `forward`), `restore-intent`.
//! Object map keys are `${kind}:${id}` so a record and a blob never collide.
//! The walk is deliberately UNBOUNDED — a bounded mark set is not a cheaper
//! answer, it is a wrong one.

use std::collections::HashSet;
use std::path::PathBuf;

use checkpoint_cas::BlobReader;
use checkpoint_format::heads::is_workspace_head;
use checkpoint_format::{JsonObject, JsonValue, RecordId};

use crate::error::{refusal, Error};
use crate::heads::HeadStoreReader;
use crate::horizon::JournalHorizon;
use crate::journal::{JournalReader, JournalRow};
use crate::js::{js_field, js_string, js_truthy};
use crate::lanes::LaneRegistryReader;
use crate::records::RecordStoreReader;

pub(crate) mod walk;
use walk::reachable_objects_with;

/// Object kinds this walk can name. The wire strings build the
/// `${kind}:${id}` mark keys so a record and a blob never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    /// A checkpoint record under `records/`.
    Record,
    /// A content-addressed blob under `objects/`.
    Blob,
}

impl ObjectKind {
    /// The pinned wire string (`record` / `blob`).
    pub fn as_str(self) -> &'static str {
        match self {
            ObjectKind::Record => "record",
            ObjectKind::Blob => "blob",
        }
    }
}

/// How a root came to be a root — carried so a receipt can say WHY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RootKind {
    /// A named head.
    Head,
    /// The current head.
    Current,
    /// A promotion pin (its OWN root label).
    Promoted,
    /// A journal undo/redo snapshot.
    Journal,
    /// An in-flight restore's rescue ref.
    RestoreIntent,
    /// An immutable checkpoint pinned by the protected-leaf broker prototype
    /// (archived at tag `archive/prototypes-2026-11-02` in the private archive; no build on main produces one, and GC
    /// refuses a store that carries broker pins).
    BrokerPin,
}

impl RootKind {
    /// The pinned wire string (`head` / `current-head` / `promoted-pin` /
    /// `journal` / `restore-intent`).
    pub fn as_str(self) -> &'static str {
        match self {
            RootKind::Head => "head",
            RootKind::Current => "current-head",
            RootKind::Promoted => "promoted-pin",
            RootKind::Journal => "journal",
            RootKind::RestoreIntent => "restore-intent",
            RootKind::BrokerPin => "broker-pin",
        }
    }
}

/// THE SNAPSHOT FIELDS A JOURNAL ROW ACTUALLY CARRIES — both of them.
pub const JOURNAL_SNAPSHOT_KEYS: [&str; 2] = ["inverse", "forward"];

/// The horizon's arming line (`JOURNAL_HORIZON_ARMED`). Armed means journal
/// entries can stop being ROOTS — deleting is GC's separate
/// constant and stays out of this read-only crate entirely.
pub const JOURNAL_HORIZON_ARMED: bool = true;

/// One root: what it points at, and why it is one.
#[derive(Debug, Clone, PartialEq)]
pub struct Root {
    pub kind: RootKind,
    pub name: String,
    pub checkpoint_id: String,
}

impl Root {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("kind", JsonValue::from(self.kind.as_str())),
            ("name", JsonValue::from(self.name.as_str())),
            (
                "checkpoint_id",
                JsonValue::from(self.checkpoint_id.as_str()),
            ),
        ]))
    }
}

/// One reachable object: `${kind}:${id}`, its byte size, and every root
/// label that keeps it (a record reached from two roots carries both —
/// "why is this kept" has more than one true answer).
#[derive(Debug, Clone, PartialEq)]
pub struct ReachableObject {
    pub kind: ObjectKind,
    pub id: String,
    pub bytes: u64,
    pub roots: Vec<String>,
}

impl ReachableObject {
    /// The wire shape `{kind, hash|id, bytes, roots}` — blobs carry their
    /// id under `hash`, records under `id`.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("kind", JsonValue::from(self.kind.as_str())),
            ("id", JsonValue::from(self.id.as_str())),
            ("bytes", JsonValue::Int(self.bytes as i64)),
            (
                "roots",
                JsonValue::Array(
                    self.roots
                        .iter()
                        .map(|r| JsonValue::from(r.as_str()))
                        .collect(),
                ),
            ),
        ]))
    }
}

/// The outcome of a walk that may refuse to answer. `CannotTell` carries a
/// reason and a detail naming the thing that was unreadable — a collector
/// that cannot say which object it could not read cannot be debugged by the
/// person whose data it is about to delete.
#[derive(Debug, Clone, PartialEq)]
pub enum WalkOutcome<T> {
    Complete(T),
    CannotTell { reason: String, detail: JsonObject },
}

impl<T> WalkOutcome<T> {
    pub fn is_complete(&self) -> bool {
        matches!(self, WalkOutcome::Complete(_))
    }
}

fn cannot_tell<T>(reason: &str, detail: JsonObject) -> WalkOutcome<T> {
    WalkOutcome::CannotTell {
        reason: reason.to_string(),
        detail,
    }
}

/// What `collectRoots` returns on a complete walk: the roots plus the
/// journal accounting (`considered`/`rooted`/`beyond_horizon`/`horizoned`)
/// — what the horizon did, counted, never a quietly shorter list.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectedRoots {
    pub roots: Vec<Root>,
    pub journal: JsonObject,
}

/// The stores the walk reads from.
pub struct WalkStores<'a> {
    pub records: &'a RecordStoreReader,
    pub heads: &'a HeadStoreReader,
    pub journal: &'a JournalReader,
    pub blobs: &'a BlobReader,
    pub registry: &'a LaneRegistryReader,
    /// Store paths. Retained for API stability; record byte
    /// sizes now come from `records.byte_size` through the rooted handle.
    pub records_dir: PathBuf,
}

/// A head that is not there and a head we could not read are DIFFERENT
/// facts: `head/missing` is the recognized absence;
/// every other failure is a refusal to answer, never a quietly shorter
/// root list.
fn read_head_for_root(
    heads: &HeadStoreReader,
    name: &str,
) -> Result<WalkOutcome<Option<JsonValue>>, Error> {
    match heads.read(name) {
        Ok(head) => Ok(WalkOutcome::Complete(Some(head))),
        Err(err) => {
            // MUTANT:roots-swallow-an-unreadable-head
            if matches!(&err, Error::Checkpoint(e) if e.code == "head/missing") {
                Ok(WalkOutcome::Complete(None))
            } else {
                Ok(cannot_tell(
                    "head-unreadable",
                    JsonObject::from([
                        ("name", JsonValue::from(name)),
                        ("code", JsonValue::from(err.code_string())),
                    ]),
                ))
            }
        }
    }
}

/// Add one root or return the conservative answer for a target shape that
/// cannot name a record. Missing/non-string/empty ids used to be silently
/// skipped, which made the root set shorter exactly where GC needs a proof.
/// Nonempty malformed strings still enter the walk and retain the existing
/// downstream `record-unreadable` classification.
fn add_root(
    roots: &mut Vec<Root>,
    seen: &mut HashSet<String>,
    kind: RootKind,
    name: &str,
    checkpoint_id: &JsonValue,
) -> Option<WalkOutcome<CollectedRoots>> {
    let Some(id) = checkpoint_id.as_str().filter(|id| !id.is_empty()) else {
        return Some(cannot_tell(
            "root-checkpoint-id-malformed",
            JsonObject::from([
                ("kind", JsonValue::from(kind.as_str())),
                ("name", JsonValue::from(name)),
                ("checkpoint_id", checkpoint_id.clone()),
            ]),
        ));
    };
    let key = format!("{}:{name}:{id}", kind.as_str());
    if seen.insert(key) {
        roots.push(Root {
            kind,
            name: name.to_string(),
            checkpoint_id: id.to_string(),
        });
    }
    None
}

/// Every root, enumerated in one place, each carrying why it is one
/// REFUSES to answer (cannot-tell) rather than returning a
/// short list — a shorter root list is exactly the shape of the accident.
///
/// `read_intent` reads the in-flight restore intent (`None` = no restore
/// file); `journal_horizon` is the pinned policy predicate (`None` = no
/// horizon — the ECMAScript `null`).
///
/// `closing_heads` names heads a retention plan is about to close: they are
/// SKIPPED as `head` roots (the one place a head is a root purely by being a
/// file). It exists so a read-only `gc --dry-run` can show what the closing
/// would free; a real run closes the heads FIRST and then marks with `&[]`,
/// so reachability is never computed from a hypothetical. Current-head,
/// promoted-pin and restore-intent roots are never skippable — the plan
/// never names a head those would protect, and if one did slip through they
/// would still root it.
pub fn collect_roots(
    stores: &WalkStores,
    read_intent: Option<&dyn Fn() -> Result<Option<JsonValue>, Error>>,
    journal_horizon: Option<&JournalHorizon>,
    closing_heads: &[String],
) -> Result<WalkOutcome<CollectedRoots>, Error> {
    let mut roots: Vec<Root> = Vec::new();
    let mut seen = HashSet::new();
    let listed = match stores.heads.list() {
        Ok(listed) => listed,
        Err(err) => {
            return Ok(cannot_tell(
                "heads-unreadable",
                JsonObject::from([("code", JsonValue::from(err.code_string()))]),
            ));
        }
    };

    for head in &listed {
        let name = js_field(head, "name").cloned().unwrap_or(JsonValue::Null);
        let name_str = js_string(&name);
        if closing_heads.contains(&name_str) {
            continue;
        }
        // A RESCUE HEAD IS A HEAD — roots by being heads, structurally.
        if let Some(outcome) = add_root(
            &mut roots,
            &mut seen,
            RootKind::Head,
            &name_str,
            js_field(head, "checkpoint_id").unwrap_or(&JsonValue::Null),
        ) {
            return Ok(outcome);
        } // MUTANT:roots-filter-rescue-heads
        let before = js_field(head, "previous_checkpoint_id").unwrap_or(&JsonValue::Null);
        // An older ckpt's `undo` moves a workspace's head off the saves of
        // `ckpt protect`, which are in no journal row: the head alone says where
        // it was. Kept while the record is there, or cannot be shown to be gone.
        let is_gone = |id| matches!(stores.records.has(&id), Ok(false));
        let id = before.as_str().and_then(|id| RecordId::new(id).ok());
        let is_workspace = head
            .as_object()
            .is_some_and(|head| is_workspace_head(&name_str, head));
        if is_workspace && id.is_some_and(|id| !is_gone(id)) {
            add_root(&mut roots, &mut seen, RootKind::Head, &name_str, before);
        }
        if js_field(head, "promoted").is_some_and(js_truthy) {
            // Promotion is a durable pin, recorded as its OWN root label.
            if let Some(outcome) = add_root(
                &mut roots,
                &mut seen,
                RootKind::Promoted,
                &name_str,
                js_field(head, "checkpoint_id").unwrap_or(&JsonValue::Null),
            ) {
                return Ok(outcome);
            } // MUTANT:roots-drop-promoted-pins
        }
    }

    match stores.heads.current() {
        Ok(current) => {
            // `if (current)` — ECMAScript truthiness on the name value.
            let current_name = match &current {
                crate::heads::CurrentHead::Absent => None,
                crate::heads::CurrentHead::NoName => None,
                crate::heads::CurrentHead::Name(value) => {
                    if js_truthy(value) {
                        Some(value.clone())
                    } else {
                        None
                    }
                }
            };
            if let Some(current_name) = current_name {
                let name_str = js_string(&current_name);
                match read_head_for_root(stores.heads, &name_str)? {
                    WalkOutcome::CannotTell { reason, detail } => {
                        return Ok(WalkOutcome::CannotTell { reason, detail });
                    }
                    WalkOutcome::Complete(found) => {
                        if let Some(head) = found {
                            if let Some(outcome) = add_root(
                                &mut roots,
                                &mut seen,
                                RootKind::Current,
                                &name_str,
                                js_field(&head, "checkpoint_id").unwrap_or(&JsonValue::Null),
                            ) {
                                return Ok(outcome);
                            }
                        }
                    }
                }
            }
        }
        Err(err) => {
            return Ok(cannot_tell(
                "current-head-unreadable",
                JsonObject::from([("code", JsonValue::from(err.code_string()))]),
            ));
        }
    }

    // THE JOURNAL IS A ROOT. Undo/redo restore head-state snapshots; collect
    // what a snapshot points at and undo leaves a head pointing at content
    // that is gone.
    let journal_entries = match stores.journal.entries() {
        Ok(entries) => entries,
        Err(err) => {
            // MUTANT:roots-drop-the-journal
            return Ok(cannot_tell(
                "journal-unreadable",
                JsonObject::from([("code", JsonValue::from(err.code_string()))]),
            ));
        }
    };

    let mut considered: i64 = journal_entries.len() as i64;
    let mut rooted: i64 = 0;
    let mut beyond_horizon: i64 = 0;

    for entry in &journal_entries {
        let row = JournalRow::of(entry);
        // A ROW THAT IS NOT AN OBJECT MEANS THIS FILE WAS REWRITTEN.
        if !row.is_object() {
            // MUTANT:roots-journal-malformed-entry-reads-as-no-roots
            let got = match entry {
                JsonValue::Null => "null",
                JsonValue::Bool(_) => "boolean",
                JsonValue::Int(_) | JsonValue::ApiNumber(_) => "number",
                JsonValue::Str(_) => "string",
                JsonValue::Array(_) => "object", // ECMAScript typeof [] === "object"
                JsonValue::Object(_) => unreachable!(),
            };
            return Ok(cannot_tell(
                "journal-entry-malformed",
                JsonObject::from([("got", JsonValue::from(got))]),
            ));
        }
        // BEYOND THE HORIZON IS A DECISION, NOT AN ABSENCE.
        if let Some(horizon) = journal_horizon {
            if !horizon.keeps(entry)? {
                beyond_horizon += 1; // MUTANT:roots-horizon-declines-silently
                continue;
            }
        }
        rooted += 1;

        for key in JOURNAL_SNAPSHOT_KEYS {
            // MUTANT:roots-journal-reads-forward-only
            let snapshot = js_field(entry, key);
            // A RECOGNIZED ABSENCE: undo/redo rows carry no snapshots, and
            // `load` writes `inverse: null` when there was no previous head.
            match snapshot {
                None | Some(JsonValue::Null) => continue, // MUTANT:roots-recognized-absence-becomes-cannot-tell
                _ => {}
            }
            let snapshot = snapshot.expect("checked above");
            let snapshot_heads = js_field(snapshot, "heads").and_then(JsonValue::as_object);
            let Some(snapshot_heads) = snapshot_heads else {
                // MUTANT:roots-journal-snapshot-swallowed-to-empty
                return Ok(cannot_tell(
                    "journal-snapshot-malformed",
                    JsonObject::from([
                        ("seq", row.seq().cloned().unwrap_or(JsonValue::Null)),
                        ("key", JsonValue::from(key)),
                    ]),
                ));
            };
            for (name, head) in snapshot_heads.iter() {
                // `heads[name] === null` records that the name did not exist
                // at that moment — a real state.
                if head.is_null() {
                    continue;
                }
                let command = row
                    .command()
                    .filter(|c| !c.is_null())
                    .map(js_string)
                    .unwrap_or_else(|| "command".to_string());
                if let Some(outcome) = add_root(
                    &mut roots,
                    &mut seen,
                    RootKind::Journal,
                    &format!("{command}:{name}"),
                    js_field(head, "checkpoint_id").unwrap_or(&JsonValue::Null),
                ) {
                    return Ok(outcome);
                }
            }
        }
    }

    // A RESTORE STILL IN FLIGHT: the intent carries the rescue ref for a
    // restore that has not finished; the half-written tree's ONLY way back
    // is that rescue.
    if let Some(read_intent) = read_intent {
        // MUTANT:roots-drop-the-restore-intent
        match read_intent() {
            Ok(Some(intent)) => {
                if let Err(field) = validate_restore_intent_roots(&intent) {
                    return Ok(cannot_tell(
                        "restore-intent-unreadable",
                        JsonObject::from([("field", JsonValue::from(field))]),
                    ));
                }
                if let Some(rescue_head) = js_field(&intent, "rescue_head") {
                    if js_truthy(rescue_head) {
                        let rescue = js_string(rescue_head);
                        match read_head_for_root(stores.heads, &rescue)? {
                            // MUTANT:roots-swallow-an-unreadable-rescue
                            WalkOutcome::CannotTell { reason, detail } => {
                                return Ok(WalkOutcome::CannotTell { reason, detail });
                            }
                            WalkOutcome::Complete(found) => {
                                if let Some(head) = found {
                                    if let Some(outcome) = add_root(
                                        &mut roots,
                                        &mut seen,
                                        RootKind::RestoreIntent,
                                        &rescue,
                                        js_field(&head, "checkpoint_id")
                                            .unwrap_or(&JsonValue::Null),
                                    ) {
                                        return Ok(outcome);
                                    }
                                }
                            }
                        }
                    }
                }
                // AN OPEN RESTORE CAN BE FINISHED (`--continue`) OR UNDONE
                // (`--abort`) ONLY WHILE BOTH ENDS EXIST: the checkpoint it was
                // moving to, the rescue copy taken before it began, and every
                // rescue copy a later pass took. A head that moved or was
                // deleted since must not let any of them be collected.
                let open = js_field(&intent, "phase")
                    .map(js_string)
                    .is_none_or(|phase| phase != "complete");
                if let (true, Some(lineage)) = (open, js_field(&intent, "lineage")) {
                    // MUTANT:roots-drop-the-restore-lineage
                    let mut pinned: Vec<(String, &JsonValue)> = Vec::new();
                    if let Some(id) = js_field(lineage, "target_id") {
                        pinned.push(("target".to_string(), id));
                    }
                    if let Some(id) = js_field(lineage, "rescue_id").filter(|v| js_truthy(v)) {
                        pinned.push(("rescue".to_string(), id));
                    }
                    if let Some(JsonValue::Array(later)) = js_field(lineage, "later_rescues") {
                        for (n, note) in later.iter().enumerate() {
                            if let Some(id) = js_field(note, "rescue_id").filter(|v| js_truthy(v)) {
                                pinned.push((format!("rescue-{}", n + 2), id));
                            }
                        }
                    }
                    for (label, id) in pinned {
                        if let Some(outcome) =
                            add_root(&mut roots, &mut seen, RootKind::RestoreIntent, &label, id)
                        {
                            return Ok(outcome);
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                return Ok(cannot_tell(
                    "restore-intent-unreadable",
                    JsonObject::from([("code", JsonValue::from(err.code_string()))]),
                ));
            }
        }
    }

    let journal = JsonObject::from([
        (
            "considered",
            JsonValue::Int(std::mem::take(&mut considered)),
        ),
        ("rooted", JsonValue::Int(rooted)),
        ("beyond_horizon", JsonValue::Int(beyond_horizon)),
        ("horizoned", JsonValue::Bool(journal_horizon.is_some())),
    ]);

    Ok(WalkOutcome::Complete(CollectedRoots { roots, journal }))
}

/// Validate the fields collection uses as evidence of an in-flight restore's
/// roots. Older intents can omit phase and lineage.
pub fn validate_restore_intent_roots(intent: &JsonValue) -> Result<(), &'static str> {
    let intent = intent.as_object().ok_or("intent")?;
    let is_name = |value: &JsonValue| value.as_str().is_some_and(|name| !name.is_empty());
    let is_optional_name = |value: &JsonValue| value.is_null() || is_name(value);
    let is_id = |value: &JsonValue| {
        value
            .as_str()
            .is_some_and(|id| checkpoint_format::RecordId::new(id).is_ok())
    };
    let is_optional_id = |value: &JsonValue| value.is_null() || is_id(value);
    if !intent.get("rescue_head").is_some_and(is_optional_name) {
        return Err("rescue_head");
    }
    match intent.get("phase") {
        Some(phase) if phase.as_str() == Some("complete") => {
            if intent
                .get("finished_at")
                .and_then(JsonValue::as_str)
                .and_then(checkpoint_format::parse_iso_ms_utc)
                .is_none()
            {
                return Err("finished_at");
            }
        }
        Some(phase) if matches!(phase.as_str(), Some("rescued" | "deleting" | "writing")) => {}
        Some(_) => return Err("phase"),
        None => {}
    }
    if let Some(lineage) = intent.get("lineage") {
        let lineage = lineage.as_object().ok_or("lineage")?;
        if !lineage.get("target_id").is_some_and(is_id) {
            return Err("lineage.target_id");
        }
        // The head that a load is loading; what another restore was asked for.
        let is_load = lineage.get("verb").and_then(JsonValue::as_str) == Some("load");
        let is_head = |head: &JsonValue| is_name(head) || (!is_load && head.is_null());
        if !lineage.get("target_head").is_some_and(is_head) {
            return Err("lineage.target_head");
        }
        if !lineage.get("rescue_id").is_some_and(is_optional_id) {
            return Err("lineage.rescue_id");
        }
        let later = lineage
            .get("later_rescues")
            .and_then(JsonValue::as_array)
            .ok_or("lineage.later_rescues")?;
        for note in later {
            let note = note.as_object().ok_or("lineage.later_rescues")?;
            if !note.get("rescue_head").is_some_and(is_optional_name) {
                return Err("lineage.later_rescues.rescue_head");
            }
            if !note.get("rescue_id").is_some_and(is_optional_id) {
                return Err("lineage.later_rescues.rescue_id");
            }
        }
    }
    Ok(())
}

/// Every object reachable from every root, or an honest refusal to say
/// Read each record once and retain every root label that reaches it.
/// There is deliberately NO bound: a bounded mark set is a wrong answer.
pub fn reachable_objects(
    stores: &WalkStores,
    roots: &[Root],
) -> Result<WalkOutcome<ReachableSet>, Error> {
    reachable_objects_with(stores, roots, None)
}

/// [`reachable_objects`] for a caller that wants to know what is reached
/// even when a data blob it names is absent (`verify`, which must tell a
/// missing object a live record needs from one nothing needs). A reached blob
/// that is missing is listed with zero bytes instead of ending the walk as
/// cannot-tell. Every other failure, including a missing record or lane
/// manifest (whose absence hides what else is reached), still ends it.
pub fn reachable_objects_lenient(
    stores: &WalkStores,
    roots: &[Root],
) -> Result<WalkOutcome<LenientReach>, Error> {
    let mut side = LenientSide::default();
    match reachable_objects_with(stores, roots, Some(&mut side))? {
        WalkOutcome::Complete(set) => Ok(WalkOutcome::Complete(LenientReach {
            set,
            referrers: side.referrers,
            unwalked: side.unwalked,
        })),
        WalkOutcome::CannotTell { reason, detail } => {
            Ok(WalkOutcome::CannotTell { reason, detail })
        }
    }
}

/// What the lenient walk reached: everything [`reachable_objects`] would have
/// listed, plus reached objects that are missing (blobs, and the records and
/// lane manifests whose absence the strict walk treats as ending it), who
/// referred to each, and what could not be walked because its only way in
/// was missing.
#[derive(Debug, Clone, PartialEq)]
pub struct LenientReach {
    /// Reached objects; a missing one is listed with zero bytes.
    pub set: ReachableSet,
    /// `"{kind}:{id}"` of a reached object -> the first record (or, for a
    /// root's own record, the root label) that names it.
    pub referrers: std::collections::HashMap<String, String>,
    /// Parts of the live graph that could not be walked ("parents of record
    /// X", "lane L of record R"): nothing beyond them is known.
    pub unwalked: Vec<String>,
}

#[derive(Default)]
pub(crate) struct LenientSide {
    referrers: std::collections::HashMap<String, String>,
    unwalked: Vec<String>,
}

/// A completed mark set (`{complete: true, objects, records, roots}`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReachableSet {
    /// Insertion order = first-marking order, as the ECMAScript `Map`.
    pub objects: Vec<ReachableObject>,
    pub records: i64,
    pub roots: Vec<Root>,
}

/// Total bytes of a completed mark set. Refuses to total an
/// incomplete one — `gc/incomplete-mark`.
pub fn total_bytes(marked: &WalkOutcome<ReachableSet>) -> Result<u64, Error> {
    match marked {
        WalkOutcome::Complete(set) => Ok(set.objects.iter().map(|o| o.bytes).sum()),
        WalkOutcome::CannotTell { reason, .. } => Err(refusal(
            "gc/incomplete-mark",
            "refusing to total an incomplete reachability walk",
            JsonObject::from([("reason", JsonValue::from(reason.as_str()))]),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_bytes_refuses_an_incomplete_mark() {
        let outcome: WalkOutcome<ReachableSet> = WalkOutcome::CannotTell {
            reason: "journal-unreadable".to_string(),
            detail: JsonObject::from([("code", JsonValue::from("EACCES"))]),
        };
        let err = total_bytes(&outcome).unwrap_err();
        assert_eq!(err.code_string(), "gc/incomplete-mark");
    }

    #[test]
    fn total_bytes_sums_a_complete_mark() {
        let outcome = WalkOutcome::Complete(ReachableSet {
            objects: vec![
                ReachableObject {
                    kind: ObjectKind::Record,
                    id: "a".to_string(),
                    bytes: 10,
                    roots: vec!["head:main".to_string()],
                },
                ReachableObject {
                    kind: ObjectKind::Blob,
                    id: "b".to_string(),
                    bytes: 15,
                    roots: vec!["head:main".to_string()],
                },
            ],
            records: 1,
            roots: vec![],
        });
        assert_eq!(total_bytes(&outcome).unwrap(), 25);
    }
}
