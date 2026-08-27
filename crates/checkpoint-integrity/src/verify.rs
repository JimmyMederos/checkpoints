//! `verifyStore` — IS MY STORE INTACT? Ported from the frozen
//! `verify-verb.mjs` (tree 9005218a). Three answers, never two, plus
//! `retired` for what the sweep's own receipts account for. See the crate
//! docs for the classified divergences (CL-1 above all).
//!
//! The walk answers five questions, and every failure becomes a VERDICT ROW
//! about the thing that failed — never silence, never a shortened walk:
//!
//! - Q1 every record (the verifying read re-derives both hashes) and what it
//!   claims to reference: ancestry, lane manifests, sealed ENV values;
//! - Q2 every head file, ONE AT A TIME (a bulk read would fold one torn
//!   head into `heads: 0` — the oracle's recorded defect);
//! - Q3 the journal (unreadable means undo/redo lost their history);
//! - Q4 every referenced object, RE-HASHED by streaming the bytes itself —
//!   never through `BlobReader`, whose quarantine side effect would make a
//!   diagnostic unrepeatable;
//! - Q5 orphans: counted, never judged.

use std::collections::BTreeSet;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{CheckpointError, ContentHash, RecordId};
use checkpoint_history::error::Error;
use checkpoint_history::lanes::{lane_blob_refs, read_manifest};
use checkpoint_history::store::StoreReader;

use crate::envelope::{open_all, KeyProvider, SealedEntry};
use crate::jsval::field;
use crate::receipts::{
    explain_missing_object, quarantine_copy, why_it_is_gone, StoreFs, GONE_RETIRED, GONE_UNREADABLE,
};

pub const VERIFY_SCHEMA_VERSION: i64 = 1;

/// The bytes on disk hash to the address they are filed under.
pub const VERIFY_INTACT: &str = "intact";
/// They do not — or the object is gone and nothing accounts for it.
pub const VERIFY_DAMAGED: &str = "damaged";
/// The check could not be run: an I/O condition, a missing key, --quick.
pub const VERIFY_CANNOT_TELL: &str = "cannot-tell";
/// Missing, and the sweep's own receipts say the collector took it.
pub const VERIFY_RETIRED: &str = "retired";

/// An I/O condition is not a corruption verdict (INTERFACES.md pinned set).
pub const CANNOT_TELL_CODES: [&str; 10] = [
    "EPERM",
    "EACCES",
    "EBUSY",
    "EMFILE",
    "ENFILE",
    "EAGAIN",
    "EIO",
    "ETIMEDOUT",
    "EISDIR",
    "UNKNOWN",
];

/// How many finding rows the TEXT render prints before it counts the rest.
pub const FINDING_SAMPLE: usize = 12;

const OBJECT_BLOB: &str = "blob";
const OBJECT_RECORD: &str = "record";

/// Objects are hashed with no read cap (the JS streams unbounded); the
/// RootedDir law requires a named budget, so this role's ceiling is "what
/// the store holds".
const OBJECT_BUDGET: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget {
    role: "verify-object",
    bytes: u64::MAX,
};

/// Head files: the threat-model's head budget. A head past 64 KiB refuses
/// `fs/budget-exceeded`, which classifies CANNOT-TELL (FS-THREAT-MODEL §8
/// B2/B3): a self-chosen budget breach on read is honesty about OUR limit,
/// never a statement about the bytes — the JS reads and parses that head
/// fine, so calling it damaged would be a false corruption verdict.
const HEAD_BUDGET: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget::HEAD;

/// Which verdict a bare errno spelling is: an fs condition we could not see
/// past is cannot-tell; anything else is a statement about the bytes. Typed
/// (`area/code`) errors go through [`classify_checkpoint_error`], which also
/// consults the errno a wrapper carries in `detail.code`.
mod evidence;
mod render;
mod scan;

pub fn classify_error_code(code: &str) -> &'static str {
    evidence::classify_error_code(code)
}

pub fn verify_store(
    store: &StoreReader,
    key_provider: Option<&dyn KeyProvider>,
    read_data: bool,
    now: impl Fn() -> f64,
) -> Result<JsonValue, Error> {
    scan::verify_store(store, key_provider, read_data, now)
}

pub fn format_bytes(count: i64) -> String {
    render::format_bytes(count)
}

pub fn render_verify(verdict: &JsonValue) -> Vec<String> {
    render::render_verify(verdict)
}
