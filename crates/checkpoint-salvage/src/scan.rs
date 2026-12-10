//! The store scan: enumerate every member class on disk and authenticate
//! each one from first principles — record ids and integrity hashes,
//! blob content addresses, the config stamp
//! — through the rooted, no-follow, budget-bounded reads of
//! checkpoint-fs. Nothing here writes to the source store; the read-only
//! nucleus does NOT quarantine (see `checkpoint-cas`).
//!
//! Authentication is independent of checkpoint-cas / checkpoint-history /
//! checkpoint-integrity by construction: everything is re-derived from
//! checkpoint-format primitives over bytes read under containment.

use std::collections::BTreeMap;

use checkpoint_format::heads::decode_current_head;
use checkpoint_format::records::{assert_supported_schema, verify_record};
use checkpoint_format::{
    decode_config, decode_head, parse_json_bytes, CheckpointError, Head, JsonObject, JsonValue,
    StoreConfig,
};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, RootedDir};

use crate::journal::{scan_journal_with, JournalScan};
use crate::verdict::{classify_error, State};
use checkpoint_fs::budget::BudgetPolicy;

/// CAS object read budget: mirrors the engine's `MAX_READ_BYTES`
/// (256 MiB) carried by checkpoint-cas/checkpoint-reconcile. A blob larger
/// than this is cannot-tell (§8 B2), never damage. Operator-raisable through
/// the `cas-object` policy role.
pub const CAS_OBJECT_BUDGET: ByteBudget = ByteBudget::custom("cas-object", 256 * 1024 * 1024);

/// A 64-lowercase-hex address (CAS blob or record id).
pub fn is_hex_address(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// One scanned record member.
#[derive(Debug)]
pub struct RecordScan {
    /// The id implied by where the file sits (`records/<hh>/<id>.json`).
    pub filed_id: String,
    pub state: State,
    /// Set when the content verified: the id the bytes actually carry.
    /// Equals `filed_id` unless the record was misfiled.
    pub verified_id: Option<String>,
    /// The verified record value (raw object), for lanes/parents walking.
    pub record: Option<checkpoint_format::JsonObject>,
    pub bytes: u64,
    /// Filed somewhere other than its verified address (wrong shard or
    /// wrong filename); authentic content, honest note.
    pub misfiled: bool,
    /// The relative path inside the store (for the report and copying).
    pub rel_path: String,
}

/// One scanned blob member.
#[derive(Debug)]
pub struct BlobScan {
    /// The address implied by where the bytes sit (`objects/<hh>/<hash>`),
    /// when the filename is a well-formed address at all.
    pub filed_hash: Option<String>,
    pub state: State,
    /// The sha256 of the bytes actually read (the truth about the content).
    pub actual_hash: Option<String>,
    pub bytes: u64,
    /// Filename was not a well-formed address, or the shard was wrong.
    pub misplaced: bool,
    pub rel_path: String,
}

/// One scanned head member.
#[derive(Debug)]
pub struct HeadScan {
    /// The head filename (`heads/<encoded>.json`).
    pub file: String,
    pub state: State,
    pub head: Option<Head>,
    /// Embedded name disagrees with the filename — accepted per
    /// `STORE-FORMAT.md` §5 V10, reported, never refused.
    pub name_mismatch: bool,
    pub bytes: u64,
}

/// The member-directory scan state: a directory that cannot be enumerated
/// makes its whole member class cannot-tell (`heads-unreadable` /
/// `record-listing` — an unreadable directory is an unknown store, not an
/// empty one).
#[derive(Debug)]
pub struct DirScan {
    /// None = enumerated fine; Some(state) = absent or unreadable.
    pub state: State,
}

impl DirScan {
    fn enumerated() -> Self {
        DirScan {
            state: State::Intact,
        }
    }
}

/// The whole store, scanned.
#[derive(Debug)]
pub struct StoreScan {
    pub config: State,
    pub config_value: Option<StoreConfig>,
    pub current_head: State,
    /// The current head name when the file parsed.
    pub current_name: Option<String>,
    pub heads_dir: DirScan,
    pub heads: Vec<HeadScan>,
    pub records_dir: DirScan,
    pub records: Vec<RecordScan>,
    pub objects_dir: DirScan,
    pub blobs: Vec<BlobScan>,
    pub journal: JournalScan,
    /// `restore/restore-intent.json` when present (parsed value carried for
    /// the restore-intent root).
    pub restore_intent: State,
    pub restore_intent_value: Option<checkpoint_format::JsonObject>,
    /// `quarantine/` contents (names), when the dir exists — evidence, not
    /// membership. Unreadable quarantine is noted, not fatal.
    pub quarantine: State,
    pub quarantine_files: Vec<String>,
    /// Members of the store root this tool does not know: reported, never
    /// read as damage (unknown files are not a store member class).
    pub unknown_members: Vec<String>,
    /// Whether the root could be listed at all. `Intact` when it was; an
    /// unreadable root or a listing past the `dir-entries` budget is
    /// cannot-tell, and `unknown_members` is then not a complete answer.
    pub unknown_members_state: State,
    /// Authentic records by verified id, for the reachability walk.
    pub authentic_records: BTreeMap<String, usize>,
    /// Where each authentic PACKED object's bytes sit (first location).
    pub packed_sources: BTreeMap<String, crate::pack::PackedSource>,
}

/// Every name the engine creates directly under a store root. A name not
/// listed here is reported as an unknown member (evidence, never damage).
const KNOWN_ROOT_MEMBERS: [&str; 15] = [
    // Derived, non-authoritative stat cache (checkpoint-capture); never
    // evidence about the store's members.
    "cache",
    "store.json",
    "current-head.json",
    "heads",
    "records",
    "objects",
    "tmp",
    "journal.jsonl",
    "journal-pending",
    "quarantine",
    "lock.json",
    // The never-renamed file whose OS lock serialises changes to lock.json.
    "lock.guard",
    "restore",
    // GC run receipts and the receipt-overflow ledger.
    "gc",
    // The registry of adopted workspaces (`ws adopt`).
    "workspaces",
];

fn dir_state(result: &State) -> DirScan {
    DirScan {
        state: result.clone(),
    }
}

/// Enumerate the shard dirs of `objects/` or `records/` and stream-hash or
/// read each member. Shards that are not 2-hex directories and member names
/// that are not addresses are reported as misplaced/misfiled, never
/// silently skipped: an inventory that drops what it cannot classify is the
/// lie this tool exists to refute.
///
/// Calibrated default budgets; the operator override path is
/// [`scan_store_with`].
pub fn scan_store<D: DirHandle>(root: &RootedDir<D>) -> StoreScan {
    scan_store_with(root, &BudgetPolicy::new())
}

/// [`scan_store`] under an explicit operator budget policy: each member
/// class reads under `policy.apply(<role default>)`, so a valid historical
/// member over the calibrated default is admitted by the operator's named
/// raise, never by a weakened system.
pub fn scan_store_with<D: DirHandle>(root: &RootedDir<D>, policy: &BudgetPolicy) -> StoreScan {
    let (config, config_value) = scan_config_value_with(root, policy);
    let (current_head, current_name) = scan_current_head(root, policy);
    let (heads_dir, heads) = scan_heads(root, policy);
    let (records_dir, records) = scan_records(root, policy);
    let (objects_dir, mut blobs) = scan_objects(root, policy);
    // Packed objects join the loose ones. An authentic packed copy of an
    // object whose loose copy is already authentic adds no second row.
    let packs = crate::pack::scan_packs(root, policy);
    let loose_authentic: std::collections::BTreeSet<String> = blobs
        .iter()
        .filter(|b| b.state == State::Authentic)
        .filter_map(|b| b.filed_hash.clone())
        .collect();
    blobs.extend(packs.blobs.into_iter().filter(|b| {
        !(b.state == State::Authentic
            && b.filed_hash
                .as_ref()
                .is_some_and(|hash| loose_authentic.contains(hash)))
    }));
    blobs.sort_by(|a, b| {
        a.rel_path
            .cmp(&b.rel_path)
            .then_with(|| a.filed_hash.cmp(&b.filed_hash))
    });
    let packed_sources = packs.sources;
    // The witness (intact row count + payload digest) is rolled while
    // streaming — no line bytes are retained for it (seam 2).
    let journal = scan_journal_with(root, policy, false);
    let (restore_intent, restore_intent_value) = scan_restore_intent(root, policy);
    let (quarantine, quarantine_files) = scan_quarantine(root);
    let (unknown_members_state, unknown_members) = scan_unknown_members(root, policy);

    let authentic_records = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| record.verified_id.as_ref().map(|id| (id.clone(), index)))
        .collect();

    StoreScan {
        config,
        config_value,
        current_head,
        current_name,
        heads_dir,
        heads,
        records_dir,
        records,
        objects_dir,
        blobs,
        journal,
        restore_intent,
        restore_intent_value,
        quarantine,
        quarantine_files,
        unknown_members,
        unknown_members_state,
        authentic_records,
        packed_sources,
    }
}

/// The decoded config when it authenticated (used for informational fields).
/// Calibrated default budget; the operator override path is
/// [`scan_config_value_with`].
pub fn scan_config_value<D: DirHandle>(root: &RootedDir<D>) -> (State, Option<StoreConfig>) {
    scan_config_value_with(root, &BudgetPolicy::new())
}

/// [`scan_config_value`] under an explicit operator budget policy.
pub fn scan_config_value_with<D: DirHandle>(
    root: &RootedDir<D>,
    policy: &BudgetPolicy,
) -> (State, Option<StoreConfig>) {
    match root.read_file_bounded("store.json", policy.apply(ByteBudget::STORE_CONFIG)) {
        Ok(Some(bytes)) => match std::str::from_utf8(&bytes) {
            Ok(text) => match decode_config(text, "<store>") {
                Ok(config) => (State::Authentic, Some(config)),
                Err(error) => (classify_error(&error), None),
            },
            Err(_) => (
                State::Damaged {
                    code: "json/invalid-utf8".to_string(),
                    detail: "store.json is not valid UTF-8".to_string(),
                },
                None,
            ),
        },
        Ok(None) => (State::Absent, None),
        Err(error) => (classify_error(&error), None),
    }
}

fn scan_current_head<D: DirHandle>(
    root: &RootedDir<D>,
    policy: &BudgetPolicy,
) -> (State, Option<String>) {
    match root.read_file_bounded("current-head.json", policy.apply(ByteBudget::CURRENT_HEAD)) {
        Ok(Some(bytes)) => match std::str::from_utf8(&bytes) {
            Ok(text) => match decode_current_head(text) {
                Ok(name) => (State::Intact, Some(name)),
                Err(error) => (classify_error(&error), None),
            },
            Err(_) => (
                State::Damaged {
                    code: "json/invalid-utf8".to_string(),
                    detail: "current-head.json is not valid UTF-8".to_string(),
                },
                None,
            ),
        },
        Ok(None) => (State::Absent, None),
        Err(error) => (classify_error(&error), None),
    }
}

fn scan_heads<D: DirHandle>(
    root: &RootedDir<D>,
    policy: &BudgetPolicy,
) -> (DirScan, Vec<HeadScan>) {
    let entries = match root.read_dir("heads") {
        Ok(Some(entries)) => entries,
        Ok(None) => return (dir_state(&State::Absent), Vec::new()),
        Err(error) => return (dir_state(&classify_error(&error)), Vec::new()),
    };
    let mut heads = Vec::new();
    for entry in entries {
        let name = entry.name.to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            // Unknown member of heads/: reported as an unknown-member row by
            // the report layer via a pseudo-scan with a damaged-free state.
            heads.push(HeadScan {
                file: name,
                state: State::Damaged {
                    code: "recover/unknown-head-file".to_string(),
                    detail: "heads/ holds a file that is not a head name".to_string(),
                },
                head: None,
                name_mismatch: false,
                bytes: 0,
            });
            continue;
        }
        let rel = format!("heads/{name}");
        let scan = match root.read_file_bounded(&rel, policy.apply(ByteBudget::HEAD)) {
            Ok(Some(bytes)) => {
                let (state, head) = match std::str::from_utf8(&bytes) {
                    Ok(text) => match decode_head(text) {
                        Ok(head) => (State::Intact, Some(head)),
                        Err(error) => (classify_error(&error), None),
                    },
                    Err(_) => (
                        State::Damaged {
                            code: "json/invalid-utf8".to_string(),
                            detail: format!("head file {rel} is not valid UTF-8"),
                        },
                        None,
                    ),
                };
                let name_mismatch = head
                    .as_ref()
                    .map(|head| {
                        checkpoint_format::heads::encode_uri_component(&head.name)
                            != name.trim_end_matches(".json")
                    })
                    .unwrap_or(false);
                HeadScan {
                    file: name,
                    state,
                    head,
                    name_mismatch,
                    bytes: bytes.len() as u64,
                }
            }
            Ok(None) => continue, // vanished between listing and open (R3)
            Err(error) => HeadScan {
                file: name,
                state: classify_error(&error),
                head: None,
                name_mismatch: false,
                bytes: 0,
            },
        };
        heads.push(scan);
    }
    heads.sort_by(|a, b| a.file.cmp(&b.file));
    (DirScan::enumerated(), heads)
}

fn scan_records<D: DirHandle>(
    root: &RootedDir<D>,
    policy: &BudgetPolicy,
) -> (DirScan, Vec<RecordScan>) {
    let shards = match root.read_dir("records") {
        Ok(Some(entries)) => entries,
        Ok(None) => return (dir_state(&State::Absent), Vec::new()),
        Err(error) => return (dir_state(&classify_error(&error)), Vec::new()),
    };
    let mut records = Vec::new();
    for shard in shards {
        let shard_name = shard.name.to_string_lossy().into_owned();
        let shard_ok = shard_name.len() == 2
            && shard_name
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        let entries = match root.read_dir(&format!("records/{shard_name}")) {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(error) => {
                // An unreadable shard: every record it might hold is
                // unknown. One row names the shard, not silence.
                records.push(RecordScan {
                    filed_id: format!("<shard {shard_name}>"),
                    state: classify_error(&error),
                    verified_id: None,
                    record: None,
                    bytes: 0,
                    misfiled: false,
                    rel_path: format!("records/{shard_name}"),
                });
                continue;
            }
        };
        for entry in entries {
            let file = entry.name.to_string_lossy().into_owned();
            let rel = format!("records/{shard_name}/{file}");
            let filed_id = file.trim_end_matches(".json").to_string();
            let well_formed = file.ends_with(".json")
                && is_hex_address(&filed_id)
                && shard_ok
                && filed_id.starts_with(&shard_name);
            match root.read_file_bounded(&rel, policy.apply(ByteBudget::RECORD)) {
                Ok(Some(bytes)) => {
                    records.push(authenticate_record(filed_id, rel, &bytes, !well_formed));
                }
                Ok(None) => continue, // vanished between listing and open (R3)
                Err(error) => records.push(RecordScan {
                    filed_id,
                    state: classify_error(&error),
                    verified_id: None,
                    record: None,
                    bytes: 0,
                    misfiled: !well_formed,
                    rel_path: rel,
                }),
            }
        }
    }
    records.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    (DirScan::enumerated(), records)
}

/// Authenticate one record's bytes: parse → schema major → both hashes —
/// the exact `RecordStore.read` pipeline, rebuilt
/// from checkpoint-format primitives. Read tolerance R4 is inherited:
/// non-canonical bytes verify when the parsed content's hashes match.
fn authenticate_record(
    filed_id: String,
    rel_path: String,
    bytes: &[u8],
    misfiled: bool,
) -> RecordScan {
    let fail = |error: CheckpointError, filed_id: &str, rel_path: &str| RecordScan {
        filed_id: filed_id.to_string(),
        state: classify_error(&error),
        verified_id: None,
        record: None,
        bytes: bytes.len() as u64,
        misfiled,
        rel_path: rel_path.to_string(),
    };
    let value = match parse_json_bytes(bytes) {
        Ok(value) => value,
        Err(error) => return fail(error, &filed_id, &rel_path),
    };
    if let Err(error) = assert_supported_schema(&value) {
        return fail(error, &filed_id, &rel_path);
    }
    let Some(object) = value.as_object() else {
        return fail(
            checkpoint_format::error::refusal(
                "record/invalid-schema-version",
                "checkpoint record is not a JSON object",
                checkpoint_format::JsonObject::new(),
            ),
            &filed_id,
            &rel_path,
        );
    };
    if let Err(error) = verify_record(object) {
        return fail(error, &filed_id, &rel_path);
    }
    let verified_id = object
        .get("id")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    let truly_misfiled = misfiled || verified_id.as_deref() != Some(filed_id.as_str());
    RecordScan {
        filed_id,
        state: State::Authentic,
        verified_id,
        record: Some(object.clone()),
        bytes: bytes.len() as u64,
        misfiled: truly_misfiled,
        rel_path,
    }
}

fn scan_objects<D: DirHandle>(
    root: &RootedDir<D>,
    policy: &BudgetPolicy,
) -> (DirScan, Vec<BlobScan>) {
    let shards = match root.read_dir("objects") {
        Ok(Some(entries)) => entries,
        Ok(None) => return (dir_state(&State::Absent), Vec::new()),
        Err(error) => return (dir_state(&classify_error(&error)), Vec::new()),
    };
    let mut blobs = Vec::new();
    for shard in shards {
        let shard_name = shard.name.to_string_lossy().into_owned();
        // `objects/pack/` is scanned by `pack::scan_packs`.
        if shard_name == "pack" {
            continue;
        }
        let shard_ok = shard_name.len() == 2
            && shard_name
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        let entries = match root.read_dir(&format!("objects/{shard_name}")) {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(error) => {
                blobs.push(BlobScan {
                    filed_hash: None,
                    state: classify_error(&error),
                    actual_hash: None,
                    bytes: 0,
                    misplaced: false,
                    rel_path: format!("objects/{shard_name}"),
                });
                continue;
            }
        };
        for entry in entries {
            let file = entry.name.to_string_lossy().into_owned();
            let rel = format!("objects/{shard_name}/{file}");
            let well_formed =
                is_hex_address(&file) && shard_ok && file.starts_with(shard_name.as_str());
            match root.hash_file_streaming(&rel, policy.apply(CAS_OBJECT_BUDGET)) {
                Ok(Some((outcome, actual))) => {
                    let authentic = well_formed && actual == file;
                    blobs.push(BlobScan {
                        filed_hash: well_formed.then_some(file.clone()),
                        state: if authentic {
                            State::Authentic
                        } else if well_formed {
                            State::Damaged {
                                code: "cas/corrupt-object".to_string(),
                                detail: format!(
                                    "object {file} failed verification (bytes hash to {actual}); the read-only recovery scan never quarantines and never serves these bytes"
                                ),
                            }
                        } else {
                            // No well-formed address to check against: the
                            // bytes hash to `actual`, which is all we know.
                            State::Authentic
                        },
                        actual_hash: Some(actual),
                        bytes: outcome.bytes,
                        misplaced: !well_formed,
                        rel_path: rel,
                    });
                }
                Ok(None) => continue, // vanished (R3)
                Err(error) => blobs.push(BlobScan {
                    filed_hash: well_formed.then_some(file),
                    state: classify_error(&error),
                    actual_hash: None,
                    bytes: 0,
                    misplaced: !well_formed,
                    rel_path: rel,
                }),
            }
        }
    }
    blobs.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    (DirScan::enumerated(), blobs)
}

fn scan_restore_intent<D: DirHandle>(
    root: &RootedDir<D>,
    policy: &BudgetPolicy,
) -> (State, Option<checkpoint_format::JsonObject>) {
    match root.read_file_bounded(
        "restore/restore-intent.json",
        policy.apply(ByteBudget::RESTORE_INTENT),
    ) {
        Ok(Some(bytes)) => match parse_json_bytes(&bytes) {
            Ok(JsonValue::Object(object)) => (State::Intact, Some(object)),
            Ok(_) => (
                State::Damaged {
                    code: "recover/restore-intent-shape".to_string(),
                    detail: "restore-intent.json is not a JSON object".to_string(),
                },
                None,
            ),
            Err(error) => (classify_error(&error), None),
        },
        Ok(None) => (State::Absent, None),
        Err(error) => (classify_error(&error), None),
    }
}

fn scan_quarantine<D: DirHandle>(root: &RootedDir<D>) -> (State, Vec<String>) {
    match root.read_dir("quarantine") {
        Ok(Some(entries)) => {
            let mut files: Vec<String> = entries
                .iter()
                .map(|e| e.name.to_string_lossy().into_owned())
                .collect();
            files.sort();
            (State::Intact, files)
        }
        Ok(None) => (State::Absent, Vec::new()),
        Err(error) => (classify_error(&error), Vec::new()),
    }
}

fn scan_unknown_members<D: DirHandle>(
    root: &RootedDir<D>,
    policy: &BudgetPolicy,
) -> (State, Vec<String>) {
    // The rooted authority refuses `read_dir(".")` (every relative path
    // must name a component), so the root is listed through its own handle.
    // The listing is bounded by the `dir-entries` role like every other
    // enumeration of a store member, and a failure is an answer (cannot-tell),
    // never an empty list that reads as "no unknown members".
    let budget = policy.apply(ByteBudget::DIR_ENTRIES);
    let listing = root.walk_root().and_then(|dir| {
        dir.entries_limited(budget.bytes).map_err(|error| {
            if error.kind() == std::io::ErrorKind::QuotaExceeded {
                checkpoint_fs::error::budget_exceeded(
                    ".",
                    budget.role,
                    budget.bytes + 1,
                    budget.bytes,
                )
            } else {
                CheckpointError::io(
                    error,
                    "read_dir failed for the store root",
                    JsonObject::new(),
                )
            }
        })
    });
    unknown_members_of(listing)
}

/// Classify a listing of the store root. A listing that failed is a statement
/// about access (cannot-tell), never an empty list.
fn unknown_members_of(
    listing: Result<Vec<checkpoint_fs::DirEntryInfo>, CheckpointError>,
) -> (State, Vec<String>) {
    let entries = match listing {
        Ok(entries) => entries,
        Err(error) => return (classify_error(&error), Vec::new()),
    };
    let mut unknown: Vec<String> = entries
        .iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .filter(|name| !KNOWN_ROOT_MEMBERS.contains(&name.as_str()))
        .collect();
    unknown.sort();
    (State::Intact, unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_listing_that_failed_is_cannot_tell_not_no_unknown_members() {
        let eacces = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let error = CheckpointError::io(eacces, "read_dir failed", JsonObject::new());
        let (state, members) = unknown_members_of(Err(error));
        assert!(members.is_empty());
        assert!(matches!(state, State::Unreadable { .. }), "got {state:?}");
        let mut verdict = crate::verdict::Verdict::Intact;
        verdict.fold(&state);
        assert_eq!(verdict, crate::verdict::Verdict::CannotTell);
    }

    #[test]
    fn a_root_listing_over_the_budget_is_cannot_tell() {
        let error = checkpoint_fs::error::budget_exceeded(".", "dir-entries", 65_537, 65_536);
        let (state, members) = unknown_members_of(Err(error));
        assert!(members.is_empty());
        assert!(matches!(state, State::Unreadable { .. }), "got {state:?}");
    }

    #[test]
    fn the_lock_guard_is_a_known_member_of_the_store_root() {
        // lock.json's companion: the never-renamed file whose OS lock
        // serialises changes to it.
        assert!(KNOWN_ROOT_MEMBERS.contains(&"lock.guard"));
        assert!(KNOWN_ROOT_MEMBERS.contains(&"lock.json"));
    }

    #[test]
    fn hex_address_rule() {
        assert!(is_hex_address(&"a".repeat(64)));
        assert!(is_hex_address(&"0123456789abcdef".repeat(4)));
        assert!(!is_hex_address(&"A".repeat(64)));
        assert!(!is_hex_address(&"g".repeat(64)));
        assert!(!is_hex_address(&"a".repeat(63)));
        assert!(!is_hex_address(""));
    }
}
