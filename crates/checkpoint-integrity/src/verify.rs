//! `verify_store` — IS MY STORE INTACT? Three answers, never two, plus
//! `retired` for what the sweep's own receipts account for. See the crate
//! docs for the classification notes.
//!
//! The walk answers five questions, and every failure becomes a VERDICT ROW
//! about the thing that failed — never silence, never a shortened walk:
//!
//! - Q1 every record (the verifying read re-derives both hashes) and what it
//!   claims to reference: ancestry, lane manifests, sealed ENV values;
//! - Q2 every head file, ONE AT A TIME (a bulk read would fold one torn
//!   head into `heads: 0`);
//! - Q3 the journal (unreadable means undo/redo lost their history);
//! - Q4 every referenced object, RE-HASHED by streaming the bytes itself —
//!   never through `BlobReader`, whose quarantine side effect would make a
//!   diagnostic unrepeatable;
//! - Q5 orphans: counted, never judged.

use checkpoint_format::value::JsonValue;
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;

use crate::envelope::KeyProvider;

pub const VERIFY_SCHEMA_VERSION: i64 = 1;

/// The bytes on disk hash to the address they are filed under.
pub const VERIFY_INTACT: &str = "intact";
/// They do not — or the object is gone and nothing accounts for it.
pub const VERIFY_DAMAGED: &str = "damaged";
/// The check could not be run: an I/O condition, a missing key, --quick.
pub const VERIFY_CANNOT_TELL: &str = "cannot-tell";
/// A store member declares a schema this verifier cannot interpret.
pub const VERIFY_UNKNOWN_SCHEMA: &str = "unknown-schema";
/// Missing, and the sweep's own receipts say the collector took it.
pub const VERIFY_RETIRED: &str = "retired";

/// An I/O condition is not a corruption verdict (STORE-FORMAT.md §7.1 pinned set).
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

/// Objects are hashed with no read cap (streamed unbounded); the
/// RootedDir law requires a named budget, so this role's ceiling is "what
/// the store holds".
const OBJECT_BUDGET: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget {
    role: "verify-object",
    bytes: u64::MAX,
};

/// Head files: the threat-model's head budget. A head past 64 KiB refuses
/// `fs/budget-exceeded`, which classifies CANNOT-TELL (FS-THREAT-MODEL §8
/// B2/B3): a self-chosen budget breach on read is honesty about OUR limit,
/// never a statement about the bytes — a head that large would read and
/// parse fine, so calling it damaged would be a false corruption verdict.
const HEAD_BUDGET: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget::HEAD;
const CURRENT_HEAD_BUDGET: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget::CURRENT_HEAD;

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

/// Verify's verdict for a typed refusal, for the other verdict verb (prove)
/// to classify the same failure the same way.
pub(crate) fn classify_checkpoint_error(
    error: &checkpoint_format::CheckpointError,
) -> &'static str {
    evidence::classify_checkpoint_error(error)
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
