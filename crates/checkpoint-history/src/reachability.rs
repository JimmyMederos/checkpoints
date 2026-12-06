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

use std::path::PathBuf;

use checkpoint_cas::BlobReader;
use checkpoint_format::{ContentHash, JsonObject, JsonValue};

use crate::error::{refusal, Error};
use crate::heads::HeadStoreReader;
use crate::horizon::JournalHorizon;
use crate::journal::{JournalReader, JournalRow};
use crate::js::{js_field, js_string, js_truthy};
use crate::lanes::{lane_blob_refs, read_manifest, LaneRegistryReader};
use crate::records::{EntryState, RecordStoreReader};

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
    seen: &mut Vec<String>,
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
    if !seen.contains(&key) {
        seen.push(key);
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
    let mut seen: Vec<String> = Vec::new();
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

/// Every object reachable from every root, or an honest refusal to say
/// The frontier is (recordId, rootLabel) pairs — a
/// record reached from two roots is marked once and carries both labels.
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
struct LenientSide {
    referrers: std::collections::HashMap<String, String>,
    unwalked: Vec<String>,
}

fn reachable_objects_with(
    stores: &WalkStores,
    roots: &[Root],
    mut lenient: Option<&mut LenientSide>,
) -> Result<WalkOutcome<ReachableSet>, Error> {
    let mut objects: Vec<ReachableObject> = Vec::new();
    // `${kind}:${id}` -> position in `objects` (insertion order lives in
    // `objects`; the map makes each note O(1), not a scan of everything
    // marked so far).
    let mut object_index: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut seen_records: Vec<String> = Vec::new(); // `${id} ${label}`
    let mut counted_records: Vec<String> = Vec::new();
    let mut record_count: i64 = 0;

    // `sizeOf`: an unreadable object size is never coerced to 0 — it is
    // UNREADABLE as its own fact, which the caller turns into cannot-tell.
    // Sizes come through the contained readers now: record files via
    // the rooted handle's lstat, blobs via `BlobReader::size` (which refuses
    // a symlinked object); neither follows a link out of the store.

    /// Size of a blob, keeping the `fs::metadata` spellings: absent
    /// reads as `ENOENT`; an unreadable/symlinked object carries the errno
    /// spelling (read back out of
    /// `cas/object-unreadable`'s detail, as `js_error_code` does).
    fn blob_size(blobs: &BlobReader, hash: &ContentHash) -> Result<u64, String> {
        match blobs.size(hash) {
            Ok(len) => Ok(len),
            Err(err) if err.code == "cas/missing-object" => Err("ENOENT".to_string()),
            Err(err) => Err(js_error_code(&Error::Checkpoint(err))),
        }
    }

    // `note`: mark one object; existing keys just gain the root label.
    macro_rules! note {
        ($kind:expr, $id:expr, $size:expr, $label:expr) => {{
            let kind: ObjectKind = $kind;
            let id: &str = $id;
            let key = format!("{}:{id}", kind.as_str());
            if let Some(&at) = object_index.get(&key) {
                let object = &mut objects[at];
                if !object.roots.contains(&$label.to_string()) {
                    object.roots.push($label.to_string());
                }
                None
            } else {
                let size: Result<u64, String> = match $size {
                    Err(ref code)
                        if lenient.is_some()
                            && kind == ObjectKind::Blob
                            && code.as_str() == "ENOENT" =>
                    {
                        Ok(0)
                    }
                    other => other,
                };
                match size {
                    Ok(bytes) => {
                        object_index.insert(key, objects.len());
                        objects.push(ReachableObject {
                            kind,
                            id: id.to_string(),
                            bytes,
                            roots: vec![$label.to_string()],
                        });
                        None
                    }
                    Err(code) => Some(cannot_tell::<ReachableSet>(
                        "object-unreadable",
                        JsonObject::from([
                            ("kind", JsonValue::from(kind.as_str())),
                            ("id", JsonValue::from(id)),
                            ("code", JsonValue::from(code)),
                        ]),
                    )),
                }
            }
        }};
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
        let seen_key = format!("{id}\u{0}{label}");
        if seen_records.contains(&seen_key) {
            continue;
        }
        seen_records.push(seen_key);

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
                if !object_index.contains_key(&key) {
                    object_index.insert(key.clone(), objects.len());
                    objects.push(ReachableObject {
                        kind: ObjectKind::Record,
                        id: entry.id.as_str().to_string(),
                        bytes: 0,
                        roots: vec![label.clone()],
                    });
                }
                side.referrers.entry(key).or_insert(referrer);
                side.unwalked
                    .push(format!("what record {} names", entry.id.as_str()));
                continue;
            }
            // MUTANT:reach-pruned-ends-the-walk
            return Ok(cannot_tell(
                "record-pruned-or-absent",
                JsonObject::from([("id", JsonValue::from(entry.id.as_str()))]),
            ));
        }
        let record = entry.record.as_ref().expect("checked above");

        // DISTINCT RECORDS, not (record, root) pairs.
        let record_id = record.id().as_str().to_string();
        if !counted_records.contains(&record_id) {
            counted_records.push(record_id.clone());
            record_count += 1;
        }

        let record_size = stores
            .records
            .byte_size(&record.id())
            .map_err(|err| err.code_string()); // MUTANT:reach-size-swallows-to-zero
        if let Some(failed) = note!(ObjectKind::Record, &record_id, record_size, label) {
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
                manifest_size,
                label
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

            let payload = match read_manifest(stores.blobs, stores.registry, record, lane_name) {
                Ok(payload) => payload,
                Err(_) if manifest_missing && lenient.is_some() => {
                    // Listed above as a reached, missing blob; its blob refs
                    // are unknowable.
                    if let Some(side) = lenient.as_deref_mut() {
                        side.unwalked
                            .push(format!("lane {lane_name} of record {record_id}"));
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

            let refs = lane_blob_refs(lane_name, &payload)?;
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
                let blob_size = blob_size(stores.blobs, &hash);
                if let Some(failed) = note!(ObjectKind::Blob, hash.as_str(), blob_size, label) {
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
    }

    Ok(WalkOutcome::Complete(ReachableSet {
        objects,
        records: record_count,
        roots: roots.to_vec(),
    }))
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
