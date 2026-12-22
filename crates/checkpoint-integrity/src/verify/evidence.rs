use std::collections::BTreeSet;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::CheckpointError;
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;

use crate::jsval::field;
use crate::receipts::{
    explain_missing_object, quarantine_copy, why_it_is_gone, StoreFs, GONE_OVERFLOWED,
    GONE_RETIRED, GONE_UNREADABLE,
};

use super::{
    CANNOT_TELL_CODES, OBJECT_BLOB, OBJECT_RECORD, VERIFY_CANNOT_TELL, VERIFY_DAMAGED,
    VERIFY_INTACT, VERIFY_RETIRED, VERIFY_UNKNOWN_SCHEMA,
};
pub(super) fn classify_error_code(code: &str) -> &'static str {
    if CANNOT_TELL_CODES.contains(&code) {
        VERIFY_CANNOT_TELL
    } else {
        VERIFY_DAMAGED
    }
}

/// The classifier for a typed [`CheckpointError`]. Two folds beyond the
/// errno table (extended to verify):
///
/// - A wrapper that CARRIES the errno the classifier would have seen —
///   `cas/object-unreadable`'s `detail.code` is exactly that spelling — is
///   classified on the carried errno, so an EACCES/EISDIR inside the wrapper
///   is cannot-tell rather than a false damage verdict.
/// - A self-chosen budget or depth refusal (`fs/budget-exceeded`,
///   `cas/object-too-large`, `json/too-deep`) is honesty about our own
///   limit, never corruption, and must not make a store unopenable.
pub(super) fn classify_checkpoint_error(error: &CheckpointError) -> &'static str {
    if let Some(errno) = error.detail.get("code").and_then(JsonValue::as_str) {
        if CANNOT_TELL_CODES.contains(&errno) {
            return VERIFY_CANNOT_TELL;
        }
    }
    if matches!(
        error.code,
        "fs/budget-exceeded" | "cas/object-too-large" | "json/too-deep"
    ) {
        return VERIFY_CANNOT_TELL;
    }
    classify_error_code(error.code)
}

pub(super) fn classify_error(error: &Error) -> &'static str {
    match error {
        // Written by a newer ckpt. That is no statement about the bytes.
        Error::Checkpoint(error)
            if matches!(
                error.code,
                "record/unknown-schema-major" | "lane/codec-too-new"
            ) =>
        {
            VERIFY_UNKNOWN_SCHEMA
        }
        Error::Checkpoint(error) => classify_checkpoint_error(error),
        Error::Io(_) => classify_error_code(&error.code_string()),
    }
}

/// `reason(error)`: `{code}: {message}`. For raw OS errors the message is
/// Rust's `io::Error` text — see the crate's classification notes; the
/// code (which classification reads) is the exact errno spelling.
pub(super) fn reason_checkpoint(error: &CheckpointError) -> String {
    format!("{}: {}", error.code, error.message)
}

pub(super) fn reason(error: &Error) -> String {
    match error {
        Error::Checkpoint(err) => reason_checkpoint(err),
        Error::Io(err) => format!("{}: {}", checkpoint_format::os_code(err), err),
    }
}

/// The accounting for one missing object: verdict + `gone` + sentence.
pub(super) struct MissingAccount {
    pub(super) state: &'static str,
    pub(super) gone: JsonValue,
    pub(super) detail: String,
}

/// What the collector would treat as LIVE, computed once and only if some
/// object turns out to be missing: the objects reached from heads, the
/// current head, promoted pins, the journal within its horizon and an
/// in-flight restore intent, by the very walk the collector uses. A receipt
/// can explain why an object is gone; it can never excuse one of these.
pub(super) struct Live<'a> {
    store: &'a StoreReader,
    now: f64,
    reached: std::cell::OnceCell<Option<Reach>>,
}

/// The completed lenient walk, indexed.
struct Reach {
    /// `"{kind}:{id}"` -> the roots that reach it.
    roots: std::collections::HashMap<String, Vec<String>>,
    /// `"{kind}:{id}"` -> the record that names it.
    referrers: std::collections::HashMap<String, String>,
    /// Parts of the live graph that could not be walked.
    unwalked: Vec<String>,
}

impl<'a> Live<'a> {
    pub(super) fn new(store: &'a StoreReader, now: f64) -> Self {
        Live {
            store,
            now,
            reached: std::cell::OnceCell::new(),
        }
    }

    /// `Some(roots)` if a live root reaches `kind:id` (the roots' names),
    /// `Some(empty)` if none does, `None` if that cannot be said: the walk
    /// could not be completed, or part of the live graph could not be walked
    /// (its only way in was a missing record or manifest) and the object is
    /// not among the ones reached.
    fn reaching(&self, kind: &str, id: &str) -> Option<Vec<String>> {
        let reached = self.reached.get_or_init(|| {
            let roots = match self.store.roots_closing(self.now, &[]) {
                Ok(checkpoint_history::WalkOutcome::Complete(found)) => found.roots,
                _ => return None,
            };
            match self.store.reachable_lenient(&roots) {
                Ok(checkpoint_history::WalkOutcome::Complete(reach)) => Some(Reach {
                    roots: reach
                        .set
                        .objects
                        .into_iter()
                        .map(|o| (format!("{}:{}", o.kind.as_str(), o.id), o.roots))
                        .collect(),
                    referrers: reach.referrers,
                    unwalked: reach.unwalked,
                }),
                _ => None,
            }
        });
        let reach = reached.as_ref()?;
        match reach.roots.get(&format!("{kind}:{id}")) {
            Some(roots) => Some(roots.clone()),
            None if reach.unwalked.is_empty() => Some(Vec::new()),
            None => None,
        }
    }

    /// The record that names `kind:id`, for the sentence.
    fn referrer(&self, kind: &str, id: &str) -> Option<String> {
        self.reached
            .get()?
            .as_ref()?
            .referrers
            .get(&format!("{kind}:{id}"))
            .cloned()
    }
}

/// `accountForMissing(store, kind, id)` — quarantine FIRST (physical
/// evidence about THESE bytes), then the sweep's receipts, then whether a
/// live record still needs the object: a missing object that anything live
/// reaches is DAMAGED whatever the receipts say.
pub(super) fn account_for_missing(
    fs: &StoreFs,
    store: &StoreReader,
    live: &Live<'_>,
    kind: &str,
    id: &str,
) -> MissingAccount {
    if kind == OBJECT_BLOB {
        if let Some(file) = quarantine_copy(fs, &store.paths.root, id) {
            return MissingAccount {
                state: VERIFY_DAMAGED,
                gone: JsonValue::from("quarantined"),
                detail: format!(
                    "a read found these bytes CORRUPT and moved them to {} — ckpt's own quarantine, not bytes vanishing. The file is still there if you want to see what it became.",
                    file.display()
                ),
            };
        }
    }
    let gone = explain_missing_object(fs, &store.paths.root, kind, id);
    let detail = why_it_is_gone(&gone);
    // An overflowed account is retention too: the pruned run's own ledger
    // row says GC took it, so it counts as retired, with its own `gone`.
    if gone.state == GONE_RETIRED || gone.state == GONE_OVERFLOWED {
        // "Retired" is retention working, and retention only ever takes what
        // nothing live reaches. Check that, not just the receipts: a record
        // written after the sweep (or an object the sweep took in error) can
        // still need it.
        return match live.reaching(kind, id) {
            Some(roots) if roots.is_empty() => MissingAccount {
                state: VERIFY_RETIRED,
                gone: JsonValue::from(gone.state),
                detail,
            },
            Some(roots) => MissingAccount {
                state: VERIFY_DAMAGED,
                gone: JsonValue::from(gone.state),
                detail: format!(
                    "{detail} BUT a live record still reaches it ({}from {}), so it is damaged \
                     whatever the receipts say: a receipt explains why it is gone, it never \
                     makes the store intact.",
                    match live.referrer(kind, id) {
                        Some(by) => format!("named by {by}, "),
                        None => String::new(),
                    },
                    roots.join(", ")
                ),
            },
            None => MissingAccount {
                state: VERIFY_CANNOT_TELL,
                gone: JsonValue::from(gone.state),
                detail: format!(
                    "{detail} Whether a live record still reaches it could not be determined \
                     (the reachability walk did not complete, or part of the live graph \
                     could not be walked past a missing record or manifest), so retention is \
                     not being claimed."
                ),
            },
        };
    }
    // Receipts that cannot be READ are an I/O condition, not
    // a corruption verdict — cannot-tell (three-state honesty).
    if gone.state == GONE_UNREADABLE {
        return MissingAccount {
            state: VERIFY_CANNOT_TELL,
            gone: JsonValue::from(gone.state),
            detail,
        };
    }
    MissingAccount {
        state: VERIFY_DAMAGED,
        gone: JsonValue::from(gone.state),
        detail,
    }
}

/// The walk's recorder: counts and states always move together; `listed:
/// false` suppresses the ROW (the --quick case), never the arithmetic.
pub(super) struct Recorder {
    pub(super) findings: Vec<JsonValue>,
    pub(super) states: BTreeSet<&'static str>,
    pub(super) intact: u64,
    pub(super) damaged: u64,
    pub(super) cannot_tell: u64,
    pub(super) retired: u64,
    pub(super) unknown_schema: u64,
}

impl Recorder {
    pub(super) fn new() -> Self {
        Recorder {
            findings: Vec::new(),
            states: BTreeSet::new(),
            intact: 0,
            damaged: 0,
            cannot_tell: 0,
            retired: 0,
            unknown_schema: 0,
        }
    }

    pub(super) fn record(&mut self, state: &'static str, row: JsonObject, listed: bool) {
        match state {
            VERIFY_INTACT => self.intact += 1,
            VERIFY_DAMAGED => self.damaged += 1,
            VERIFY_CANNOT_TELL => self.cannot_tell += 1,
            VERIFY_RETIRED => self.retired += 1,
            VERIFY_UNKNOWN_SCHEMA => self.unknown_schema += 1,
            _ => unreachable!("verify verdict"),
        }
        self.states.insert(state);
        if state != VERIFY_INTACT && listed {
            let mut finding = JsonObject::from([("state", JsonValue::from(state))]);
            for (key, value) in row.iter() {
                finding.set(key, value.clone());
            }
            self.findings.push(JsonValue::Object(finding));
        }
    }

    /// Known damage takes precedence over unsupported schemas and other
    /// uncertainty. Retired objects do not degrade the store verdict.
    pub(super) fn worst(&self) -> &'static str {
        if self.states.contains(VERIFY_DAMAGED) {
            VERIFY_DAMAGED
        } else if self.unknown_schema != 0 {
            VERIFY_UNKNOWN_SCHEMA
        } else if self.states.contains(VERIFY_CANNOT_TELL) {
            VERIFY_CANNOT_TELL
        } else {
            VERIFY_INTACT
        }
    }
}

/// Insertion-ordered `hash -> sites` map (ECMAScript `Map`).
#[derive(Default)]
pub(super) struct Referenced {
    pub(super) order: Vec<String>,
    pub(super) map: std::collections::HashMap<String, Vec<JsonObject>>,
}

impl Referenced {
    pub(super) fn note(&mut self, hash: &str, site: JsonObject) {
        match self.map.get_mut(hash) {
            Some(sites) => sites.push(site),
            None => {
                self.order.push(hash.to_string());
                self.map.insert(hash.to_string(), vec![site]);
            }
        }
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    /// `digestOf(keys)`: sorted, newline-joined, sha256 — a constant-cost
    /// fingerprint of the exact object SET.
    pub(super) fn digest(&self) -> String {
        let mut sorted = self.order.clone();
        sorted.sort();
        checkpoint_format::sha256_hex(sorted.join("\n").as_bytes())
    }
}

/// Entry paths by content address, where the decoded payload carries them
/// (FIRST NAME WINS; the reference count is reported separately).
pub(super) fn paths_by_hash(payload: &JsonValue) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let entries = match field(payload, "entries").and_then(JsonValue::as_array) {
        Some(entries) => entries,
        None => return map,
    };
    for entry in entries {
        let (Some(hash), Some(path)) = (
            field(entry, "hash").and_then(JsonValue::as_str),
            field(entry, "path").and_then(JsonValue::as_str),
        ) else {
            continue;
        };
        map.entry(hash.to_string())
            .or_insert_with(|| path.to_string());
    }
    map
}

/// Sealed ENV values: older versions of ckpt could write them, this one does
/// not read them. The objects are checked like any other; the values inside
/// are neither damaged nor intact, so this is one cannot-tell per checkpoint.
pub(super) fn note_sealed(
    record_id: &str,
    lane: &str,
    payload: &JsonValue,
    recorder: &mut Recorder,
) {
    let sealed: usize = field(payload, "providers")
        .and_then(JsonValue::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|provider| field(provider, "entries")?.as_array())
        .map(<[JsonValue]>::len)
        .sum();
    if sealed == 0 {
        return;
    }
    recorder.record(
        VERIFY_CANNOT_TELL,
        JsonObject::from([
            ("q", JsonValue::from("sealed-entries-open")),
            ("kind", JsonValue::from(OBJECT_RECORD)),
            ("id", JsonValue::from(record_id)),
            ("lane", JsonValue::from(lane)),
            ("sealed", JsonValue::Int(sealed as i64)),
            (
                "detail",
                JsonValue::from(format!(
                    "this checkpoint holds {sealed} sealed environment value(s), which this version of ckpt does not read; they are kept, and nothing is being claimed about them"
                )),
            ),
        ]),
        true,
    );
}

/// `countOrphans(objectsDir, referenced)` — objects on disk that nothing
/// references: counted with their bytes, never called damage. Returns
/// (objects, bytes, unreadable sentence or None).
pub(super) fn count_orphans(
    fs: &StoreFs,
    store: &StoreReader,
    referenced: &Referenced,
) -> (u64, u64, Option<String>) {
    let mut objects = 0u64;
    let mut bytes = 0u64;

    fn walk(
        fs: &StoreFs,
        rel: &str,
        abs: &std::path::Path,
        referenced: &Referenced,
        objects: &mut u64,
        bytes: &mut u64,
    ) -> Option<String> {
        let entries = match fs.read_dir(rel) {
            Ok(Some(entries)) => entries,
            // A store with no objects yet (or one that vanished mid-walk).
            Ok(None) => return None,
            Err(error) => return Some(format!("{} reading {}", error.code, abs.display())),
        };
        for entry in entries {
            let name = entry.name.to_string_lossy().into_owned();
            // `objects/pack/` holds packs, not loose objects: its entries
            // are accounted for below, by what they contain.
            if rel == "objects" && name == "pack" {
                continue;
            }
            let child_rel = format!("{rel}/{name}");
            let child_abs = abs.join(&name);
            // A symlinked directory is NOT
            // recursed (a link is not a directory entry) — and
            // RootedDir would refuse to follow it anyway.
            let is_dir = match entry.kind {
                checkpoint_fs::EntryKind::Dir => true,
                checkpoint_fs::EntryKind::Unknown => match fs.metadata(&child_rel) {
                    Ok(Some(meta)) => meta.kind == checkpoint_fs::EntryKind::Dir,
                    Ok(None) => continue,
                    Err(error) => {
                        return Some(format!("{} reading {}", error.code, child_abs.display()));
                    }
                },
                _ => false,
            };
            if is_dir {
                if let Some(failed) = walk(fs, &child_rel, &child_abs, referenced, objects, bytes) {
                    return Some(failed);
                }
                continue;
            }
            if referenced.contains(&name) {
                continue;
            }
            *objects += 1;
            // This lstats, never following a symlink (a report
            // column, never a verdict input). Failure costs only the size.
            if let Ok(Some(meta)) = fs.metadata(&child_rel) {
                *bytes += meta.len;
            }
        }
        None
    }

    let unreadable = walk(
        fs,
        "objects",
        &store.paths.objects_dir,
        referenced,
        &mut objects,
        &mut bytes,
    );
    // Packed objects nothing references, each counted once, and not again
    // when a loose copy of the same object was already counted above.
    if let Ok(set) = store.blobs.pack_set() {
        let mut seen: std::collections::HashSet<checkpoint_cas::pack::RawHash> =
            std::collections::HashSet::new();
        for pack in set.packs() {
            for entry in &pack.index.entries {
                let hex = checkpoint_cas::pack::hex_from_raw(&entry.hash);
                if referenced.contains(&hex) || !seen.insert(entry.hash) {
                    continue;
                }
                let loose = format!("objects/{}/{}", &hex[..2], hex);
                if matches!(fs.metadata(&loose), Ok(Some(_))) {
                    continue;
                }
                objects += 1;
                bytes += entry.len;
            }
        }
    }
    (objects, bytes, unreadable)
}
