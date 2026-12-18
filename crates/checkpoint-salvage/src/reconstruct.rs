//! Reconstruction: writing the recovered store into a NEW, witnessed-empty
//! destination — never back into the source.
//!
//! What a safe reconstruction contains, by member class:
//!
//! - **records**: every record whose content re-derived both its hashes
//!   (`authentic`), re-filed under its VERIFIED id (a misfiled record is
//!   re-addressed to the id its bytes prove — that is not minting, it is
//!   re-shelving a verified book). Damaged/unreadable records are excluded
//!   and named.
//! - **blobs**: every blob whose bytes hash to the address they sat at,
//!   verbatim; misplaced content (bad filename/shard) is re-filed under the
//!   hash its bytes actually produce — content-addressing means the name
//!   was never the authority, the hash is. Corrupt bytes are NEVER copied
//!   (the never-serve-corrupt law).
//! - **heads / current-head**: verbatim when they parse (heads carry no
//!   identity hash; V10 accepts name/filename drift).
//! - **store.json**: verbatim when its integrity hash verifies. A tampered
//!   config is excluded, NEVER re-stamped — re-stamping would mint a new
//!   claim, and minting is a writer act recovery does not have. The report
//!   says the destination needs re-bootstrap.
//! - **journal**: the intact rows, verbatim, with a tolerated torn tail
//!   dropped (exactly what the next append would heal). A
//!   torn INTERIOR means the file was rewritten — the journal is excluded
//!   wholesale and the reason named.
//! - **never copied**: `tmp/` orphans, `quarantine/`, `lock.json`,
//!   `restore/`, `gc/`, unknown members — transient or evidence, not store
//!   content.
//!
//! Destination discipline (FS-THREAT-MODEL §4.3, mirrored from the
//! reconcile materializer's scratch authority): the destination must be
//! freshly created by this call or witnessed empty by enumeration under a
//! rooted handle; the root identity is revalidated before the first write;
//! every write is a durable stage→fsync→rename→dir-fsync publication
//! (via checkpoint-fs `RootedDir::durable_write`).

use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{sha256_hex, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, HandleIdentity, PublishOptions, RootedDir};

use crate::journal::scan_journal_with;
use crate::scan::{StoreScan, CAS_OBJECT_BUDGET};
use crate::verdict::State;
use checkpoint_fs::budget::BudgetPolicy;

/// One planned copy: source-relative read path → destination-relative write
/// path, with the role budget for the re-read and the identity the bytes
/// must still prove at copy time.
#[derive(Debug, Clone)]
pub struct PlanEntry {
    pub kind: &'static str,
    pub source_rel: String,
    pub dest_rel: String,
    pub budget: ByteBudget,
    /// For records/blobs: the sha256 the CONTENT must still prove (record
    /// verification is stronger — it re-checks both hashes — but the id IS
    /// the content address only for blobs; records re-verify fully).
    pub expect_blob_hash: Option<String>,
    /// `Some((offset, len))`: the bytes are a packed object inside
    /// `source_rel` (a pack file), not a loose file. Reconstruction writes
    /// them out as an ordinary loose object.
    pub packed: Option<(u64, u64)>,
}

/// One exclusion from the reconstruction, with the reason.
#[derive(Debug, Clone)]
pub struct Exclusion {
    pub kind: &'static str,
    pub id: String,
    pub reason: String,
}

/// The reconstruction plan: pure data derived from the scan.
#[derive(Debug, Default)]
pub struct ReconstructionPlan {
    pub entries: Vec<PlanEntry>,
    pub excluded: Vec<Exclusion>,
    /// Journal republication state: include intact rows / exclude with
    /// reason / absent.
    pub journal: JournalPlan,
    pub config_included: bool,
    pub current_head_included: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum JournalPlan {
    #[default]
    Absent,
    /// Re-publish the intact rows (a tolerated torn tail is dropped). The
    /// witness pins republication to what the scan saw: `rows` is the
    /// scan-time intact row count and `digest` the sha256 of the exact byte
    /// payload to be republished (the intact lines serialized, torn tail
    /// excluded — so a tolerated torn tail still republishes). Both are
    /// rolled incrementally by the scan; nothing is retained for them.
    /// At copy time the re-scanned journal must match BOTH, or the journal
    /// is named as changed since scan and nothing is published.
    IntactRows { rows: u64, digest: String },
    /// Torn interior or unreadable: excluded, reason named.
    Excluded(String),
}

/// Derive the reconstruction plan from a scan. Pure: no I/O, no clock.
/// Calibrated default budgets; the operator override path is
/// [`plan_reconstruction_with`].
pub fn plan_reconstruction(scan: &StoreScan) -> ReconstructionPlan {
    plan_reconstruction_with(scan, &BudgetPolicy::new())
}

/// [`plan_reconstruction`] under an explicit operator budget policy: every
/// planned re-read carries the SAME policy-applied budget the scan read
/// under, so a member the operator admitted at scan time is still readable
/// at copy time (the scan/copy budgets can never disagree).
pub fn plan_reconstruction_with(scan: &StoreScan, policy: &BudgetPolicy) -> ReconstructionPlan {
    let mut plan = ReconstructionPlan::default();

    // store.json: authentic bytes only, verbatim.
    if scan.config == State::Authentic {
        plan.config_included = true;
        plan.entries.push(PlanEntry {
            kind: "config",
            source_rel: "store.json".to_string(),
            dest_rel: "store.json".to_string(),
            budget: policy.apply(ByteBudget::STORE_CONFIG),
            expect_blob_hash: None,
            packed: None,
        });
    } else if scan.config != State::Absent {
        plan.excluded.push(Exclusion {
            kind: "config",
            id: "store.json".to_string(),
            reason: exclusion_reason(&scan.config),
        });
    }

    // current-head.json: verbatim when intact.
    if scan.current_head == State::Intact {
        plan.current_head_included = true;
        plan.entries.push(PlanEntry {
            kind: "current-head",
            source_rel: "current-head.json".to_string(),
            dest_rel: "current-head.json".to_string(),
            budget: policy.apply(ByteBudget::CURRENT_HEAD),
            expect_blob_hash: None,
            packed: None,
        });
    } else if scan.current_head != State::Absent {
        plan.excluded.push(Exclusion {
            kind: "current-head",
            id: "current-head.json".to_string(),
            reason: exclusion_reason(&scan.current_head),
        });
    }

    // Heads: verbatim when intact. A dangling head (checkpoint_id absent
    // from the records) is a REAL state (`STORE-FORMAT.md`: a missing
    // head is a real state) and is carried faithfully.
    for head in &scan.heads {
        if head.state == State::Intact {
            plan.entries.push(PlanEntry {
                kind: "head",
                source_rel: format!("heads/{}", head.file),
                dest_rel: format!("heads/{}", head.file),
                budget: policy.apply(ByteBudget::HEAD),
                expect_blob_hash: None,
                packed: None,
            });
        } else {
            plan.excluded.push(Exclusion {
                kind: "head",
                id: head.file.clone(),
                reason: exclusion_reason(&head.state),
            });
        }
    }

    // Records: authentic only, re-filed under the VERIFIED id.
    for record in &scan.records {
        if record.state == State::Authentic {
            let id = record
                .verified_id
                .clone()
                .expect("authentic records carry their verified id");
            plan.entries.push(PlanEntry {
                kind: "record",
                source_rel: record.rel_path.clone(),
                dest_rel: format!("records/{}/{}.json", &id[..2], id),
                budget: policy.apply(ByteBudget::RECORD),
                expect_blob_hash: None,
                packed: None,
            });
        } else {
            plan.excluded.push(Exclusion {
                kind: "record",
                id: record.filed_id.clone(),
                reason: exclusion_reason(&record.state),
            });
        }
    }

    // Blobs: authentic bytes only, filed under the address the BYTES prove
    // (for well-formed names that is the filed address; for misplaced
    // content it is the actual hash).
    for blob in &scan.blobs {
        if blob.state == State::Authentic {
            let address = blob
                .filed_hash
                .clone()
                .or_else(|| blob.actual_hash.clone())
                .expect("an authentic blob carries a hash");
            let packed = scan.packed_sources.get(&address).filter(|source| {
                blob.rel_path.starts_with("objects/pack/") && source.len == blob.bytes
            });
            plan.entries.push(PlanEntry {
                kind: "blob",
                source_rel: packed.map_or_else(|| blob.rel_path.clone(), |s| s.rel_path.clone()),
                dest_rel: format!("objects/{}/{}", &address[..2], address),
                budget: policy.apply(CAS_OBJECT_BUDGET),
                expect_blob_hash: Some(address.clone()),
                packed: packed.map(|source| (source.offset, source.len)),
            });
        } else {
            plan.excluded.push(Exclusion {
                kind: "blob",
                id: blob
                    .filed_hash
                    .clone()
                    .unwrap_or_else(|| blob.rel_path.clone()),
                reason: exclusion_reason(&blob.state),
            });
        }
    }

    // Journal: intact rows only, pinned to the scan-time witness (row count
    // + digest of the exact republish payload, torn tail excluded — both
    // rolled incrementally by the scan, nothing retained for them).
    plan.journal = match &scan.journal.state {
        State::Absent => JournalPlan::Absent,
        State::Intact => JournalPlan::IntactRows {
            rows: scan.journal.intact_rows,
            digest: scan.journal.witness_digest.clone(),
        },
        state => JournalPlan::Excluded(exclusion_reason(state)),
    };

    plan
}

/// Read one planned source: a loose file, or a byte range of a pack.
fn read_entry_source<D: DirHandle>(
    source: &RootedDir<D>,
    entry: &PlanEntry,
) -> Result<Option<Vec<u8>>, String> {
    match entry.packed {
        Some((offset, len)) => {
            crate::pack::read_packed(source, &entry.source_rel, offset, len, entry.budget.bytes)
        }
        None => source
            .read_file_bounded(&entry.source_rel, entry.budget)
            .map_err(|error| error.code.to_string()),
    }
}

fn exclusion_reason(state: &State) -> String {
    match state {
        State::Damaged { code, detail } => format!("{code}: {detail}"),
        State::Unreadable { code, detail } => format!("{code}: {detail}"),
        other => other.label().to_string(),
    }
}

/// Authority to reconstruct into one witnessed-empty destination directory.
///
/// Constructed only by [`Self::acquire`]; the field is private so no caller
/// can forge authority over a directory whose emptiness was not witnessed.
/// Mirrors `ScratchMaterializeAuthority`'s acquisition law
/// (FS-THREAT-MODEL §4.3) without importing it — independence is the point
/// of this crate.
pub struct ReconstructAuthority<D: DirHandle> {
    root: RootedDir<D>,
}

impl<D: DirHandle> ReconstructAuthority<D> {
    /// Acquire the destination as a CONTINUOUS, handle-relative witness
    /// (FS-THREAT-MODEL §4.3; closes the TOCTOU window): one ambient acquisition
    /// (the parent, §4) and everything after it through opened handles.
    ///
    /// 1. Open the PARENT once.
    /// 2. If the child is absent, create it handle-relative
    ///    (`ensure_dir_all` — never an ambient `create_dir`, so a symlink
    ///    planted at the name between observation and creation fails
    ///    no-follow instead of being followed).
    /// 3. Acquire the child by HANDLE (`open_child_root`): a symlink
    ///    swapped in at the name fails no-follow here, typed.
    /// 4. Witness emptiness by enumerating the bound child handle itself
    ///    (`root_entries`) — the witness is a statement about the pinned
    ///    inode, never about a re-resolved path string.
    ///
    /// The authority binds to that witnessed child handle, so replacing the
    /// destination NAME after acquisition cannot redirect a single write:
    /// bytes land in the originally-witnessed empty directory wherever its
    /// name now points, and replacing it before/during acquisition fails
    /// no-follow. Zero outside writes, by construction.
    ///
    /// Refusals: `recover/dest-unnamed` (no final component),
    /// `recover/dest-vanished` (the child vanished between creation and
    /// acquisition), `recover/dest-not-empty` (the witness enumerates
    /// anything — a destination that already contains store members is
    /// non-empty by the same check).
    pub fn acquire(path: &Path) -> Result<Self, CheckpointError> {
        let display = path.display().to_string();
        let name = path.file_name().ok_or_else(|| {
            refusal(
                "recover/dest-unnamed",
                format!("destination {display} has no final component"),
                JsonObject::from([("dest", JsonValue::from(display.clone()))]),
            )
        })?;
        let parent_path = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let parent: RootedDir<D> = RootedDir::open(&parent_path)?;
        let name_str = name.to_string_lossy().into_owned();
        parent.ensure_dir_all(&name_str)?;
        let child = match parent.open_child_root(&name_str) {
            Ok(child) => child,
            Err(error) if error.code == "ENOENT" => {
                return Err(refusal(
                    "recover/dest-vanished",
                    format!("destination {display} vanished between creation and acquisition"),
                    JsonObject::from([("dest", JsonValue::from(display))]),
                ));
            }
            // A symlink (or non-directory) at the name: the typed fs refusal
            // propagates — the name was never followed.
            Err(error) => return Err(error),
        };
        let entries = child.root_entries()?;
        if !entries.is_empty() {
            let sample: Vec<JsonValue> = entries
                .iter()
                .take(5)
                .map(|e| JsonValue::Str(e.name.to_string_lossy().into_owned()))
                .collect();
            return Err(refusal(
                "recover/dest-not-empty",
                format!(
                    "destination {display} is not empty; reconstruction writes only into a freshly created or witnessed-empty directory"
                ),
                JsonObject::from([
                    ("dest", JsonValue::from(display)),
                    ("holds", JsonValue::Array(sample)),
                    ("held_count", JsonValue::Int(entries.len() as i64)),
                ]),
            ));
        }
        Ok(ReconstructAuthority { root: child })
    }

    /// The witnessed identity of the destination root (inspection hook).
    pub fn identity(&self) -> HandleIdentity {
        self.root.identity()
    }
}

/// The reconstruction receipt: what was written, what was excluded, and
/// whether anything the scan could not account for changed under us.
#[derive(Debug, Default)]
pub struct ReconstructionReceipt {
    pub written: Vec<(String, u64)>,
    pub excluded: Vec<Exclusion>,
    /// Sources that changed or vanished between scan and copy — the scan's
    /// witness no longer holds for them, so they were skipped rather than
    /// trusted.
    pub changed_since_scan: Vec<String>,
    /// The journal rows re-published (0 when the journal was absent or
    /// excluded).
    pub journal_rows: u64,
    /// A tolerated torn tail was dropped during republication.
    pub journal_torn_tail_dropped: bool,
    /// The completeness law: `true` only when every planned member was
    /// published and copy-time reverified — nothing changed under us, no
    /// planned member went unpublished, and the journal re-scan matched
    /// the scan-time witness (row count + republish-payload digest).
    pub complete: bool,
    /// Why the receipt is incomplete, one entry per affected member, each
    /// NAMING the member. Empty iff `complete`.
    pub incomplete_reasons: Vec<String>,
}

/// Execute the plan: re-read every source member through the rooted source
/// handle, RE-VERIFY it at copy time (the scan's witness is revalidated
/// before effects — a member that changed since the scan is skipped, never
/// trusted), and publish it into the destination with durable store
/// discipline.
pub fn execute_reconstruction<S: DirHandle, T: DirHandle>(
    plan: &ReconstructionPlan,
    source: &RootedDir<S>,
    authority: &ReconstructAuthority<T>,
) -> Result<ReconstructionReceipt, CheckpointError> {
    execute_reconstruction_with(plan, source, authority, &BudgetPolicy::new())
}

/// [`execute_reconstruction`] under an explicit operator budget policy (the
/// journal re-scan reads under the same per-line budget the scan did).
pub fn execute_reconstruction_with<S: DirHandle, T: DirHandle>(
    plan: &ReconstructionPlan,
    source: &RootedDir<S>,
    authority: &ReconstructAuthority<T>,
    policy: &BudgetPolicy,
) -> Result<ReconstructionReceipt, CheckpointError> {
    // Revalidate the destination witness before the first effect (§4.3).
    authority.root.revalidate()?;

    let mut receipt = ReconstructionReceipt {
        excluded: plan.excluded.clone(),
        ..ReconstructionReceipt::default()
    };

    for entry in &plan.entries {
        let bytes = match read_entry_source(source, entry) {
            Ok(Some(bytes)) => bytes,
            // Vanished or unreadable since the scan: skip, name it.
            Ok(None) => {
                receipt.changed_since_scan.push(entry.source_rel.clone());
                continue;
            }
            Err(_) => {
                receipt.changed_since_scan.push(entry.source_rel.clone());
                continue;
            }
        };
        // Copy-time re-verification. Blobs re-hash to their address;
        // records re-verify both hashes through the format primitives
        // (re-deriving identity from the bytes just read, not from the
        // scan's memory).
        if let Some(expect) = &entry.expect_blob_hash {
            if sha256_hex(&bytes) != *expect {
                receipt.changed_since_scan.push(entry.source_rel.clone());
                continue;
            }
        }
        if entry.kind == "record" {
            let still_authentic = checkpoint_format::parse_json_bytes(&bytes)
                .and_then(|value| {
                    checkpoint_format::records::assert_supported_schema(&value)?;
                    let object = value.as_object().cloned().ok_or_else(|| {
                        refusal(
                            "record/invalid-schema-version",
                            "checkpoint record is not a JSON object",
                            JsonObject::new(),
                        )
                    })?;
                    checkpoint_format::records::verify_record(&object)?;
                    Ok(object)
                })
                .ok()
                .and_then(|object| {
                    object
                        .get("id")
                        .and_then(JsonValue::as_str)
                        .map(str::to_string)
                })
                .map(|id| entry.dest_rel == format!("records/{}/{}.json", &id[..2], id))
                .unwrap_or(false);
            if !still_authentic {
                receipt.changed_since_scan.push(entry.source_rel.clone());
                continue;
            }
        }
        let outcome =
            authority
                .root
                .durable_write(&entry.dest_rel, &bytes, PublishOptions::DURABLE)?;
        let _ = outcome;
        receipt
            .written
            .push((entry.dest_rel.clone(), bytes.len() as u64));
    }

    // The journal is re-scanned at copy time in witness mode: the scan
    // builds the republish payload in ONE bounded buffer
    // (`journal-witness-bytes`, seam 2 — no per-line retention) and
    // re-derives the witness (row count + payload digest) over the CURRENT
    // file, torn-tail law included. Republication is PINNED to the
    // scan-time witness, so a journal that changed after the scan —
    // truncated to a valid prefix, emptied, grown, or rewritten
    // byte-wise — is named as changed since scan and NOTHING is published.
    // A torn-tail-only difference still republishes: the digest excludes
    // the torn tail, whose law applies to the current file.
    let mut journal_mutation: Option<String> = None;
    match &plan.journal {
        JournalPlan::Absent | JournalPlan::Excluded(_) => {}
        JournalPlan::IntactRows { rows, digest } => {
            let scan = scan_journal_with(source, policy, true);
            if scan.state == State::Intact
                && scan.intact_rows == *rows
                && scan.witness_digest == *digest
            {
                if !scan.payload.is_empty() {
                    authority.root.durable_write(
                        "journal.jsonl",
                        &scan.payload,
                        PublishOptions::DURABLE,
                    )?;
                    receipt
                        .written
                        .push(("journal.jsonl".to_string(), scan.payload.len() as u64));
                }
                receipt.journal_rows = scan.intact_rows;
                receipt.journal_torn_tail_dropped = scan.torn_tail.is_some();
            } else if scan.state == State::Intact {
                // Mutation that stays within State::Intact — invisible
                // to the re-scan state, caught by the witness.
                journal_mutation = Some(format!(
                    "journal.jsonl: changed between scan and copy (witnessed {rows} rows sha256 {}…; observed {} rows sha256 {}…)",
                    &digest[..16],
                    scan.intact_rows,
                    &scan.witness_digest[..16],
                ));
                receipt.changed_since_scan.push("journal.jsonl".to_string());
            } else {
                // Changed for the worse since the scan — including a
                // publish-pass budget refusal (the witness cap): skip, name
                // it, and carry the typed detail when the scan has one.
                let reason = match &scan.state {
                    State::Unreadable { code, detail } | State::Damaged { code, detail } => {
                        format!("journal.jsonl: {code}: {detail}")
                    }
                    _ => "journal.jsonl: changed or vanished between scan and copy".to_string(),
                };
                journal_mutation = Some(reason);
                receipt.changed_since_scan.push("journal.jsonl".to_string());
            }
        }
    }

    // The completeness law: the reconstruction is complete only if every
    // planned member was published and copy-time reverified. Anything that
    // changed or vanished between scan and copy (records, blobs, heads,
    // config, the journal re-scan) names its member; a planned member that
    // was never published and never accounted for is named too.
    let mut incomplete_reasons: Vec<String> = Vec::new();
    for path in &receipt.changed_since_scan {
        let reason = match (path.as_str(), &journal_mutation) {
            ("journal.jsonl", Some(detail)) => detail.clone(),
            _ => format!("{path}: changed or vanished between scan and copy"),
        };
        incomplete_reasons.push(reason);
    }
    let published: std::collections::BTreeSet<&str> =
        receipt.written.iter().map(|(p, _)| p.as_str()).collect();
    for entry in &plan.entries {
        if !published.contains(entry.dest_rel.as_str())
            && !receipt.changed_since_scan.contains(&entry.source_rel)
        {
            incomplete_reasons.push(format!("{}: planned but not published", entry.dest_rel));
        }
    }
    receipt.complete = incomplete_reasons.is_empty();
    receipt.incomplete_reasons = incomplete_reasons;

    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusion_reason_names_code_and_detail() {
        let reason = exclusion_reason(&State::Damaged {
            code: "cas/corrupt-object".to_string(),
            detail: "bytes hash elsewhere".to_string(),
        });
        assert_eq!(reason, "cas/corrupt-object: bytes hash elsewhere");
        assert_eq!(exclusion_reason(&State::Absent), "absent");
    }

    #[test]
    fn authority_refuses_a_non_empty_destination() {
        // Full authority behavior is covered by the integration tests; the
        // refusal itself is pure enough to check here.
        let dir =
            std::env::temp_dir().join(format!("recover-test-nonempty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = checkpoint_testdir::TestDir::adopt(dir.clone());
        std::fs::write(dir.join("something"), b"x").unwrap();
        let result = ReconstructAuthority::<checkpoint_fs::PlatformDir>::acquire(&dir);
        std::fs::remove_dir_all(&dir).ok();
        let err = match result {
            Ok(_) => panic!("non-empty destination was accepted"),
            Err(err) => err,
        };
        assert_eq!(err.code, "recover/dest-not-empty");
    }
}
