//! Store-side reads for the recovery tool, derived from the on-disk store
//! format (the record layout, manifest shape, and ref resolution here are
//! derived from the format, not shared with the engine).
//!
//! On-disk contract:
//!   `<store>/records/<2>/<id>.json`   a JSON record naming its lanes
//!   `<store>/objects/<2>/<sha256>`    a blob, named by the sha256 of its
//!                                     bytes
//!
//! CLASSIFICATION (contract-compatible safety correction, like the
//! containment correction on manifest entry paths): a naive reader reads the store with
//! plain joins under the operator-supplied `--store` and unbounded
//! whole-file slurps (trust posture "the store is mine"). This port instead
//! acquires the store ONCE through [`StoreRoot::open`]
//! (`checkpoint_fs::PlatformRootedDir`) and reads every member handle-relatively:
//! every intermediate and terminal component is no-follow and type-checked
//! (a symlink ANYWHERE in the store-side path fails typed, never followed),
//! record ids and blob hashes are validated as 64-lowercase-hex BEFORE any
//! path is constructed, and every read runs under a calibrated role
//! budget (`record` / `files-manifest` / `files-content`,
//! `checkpoint-fs/src/budget.rs`). Honest stores read byte-identically — the
//! (ignored) parity harness proves it.

mod records;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use checkpoint_format::{sha256_hex, CheckpointError, ErrorKind, JsonObject, JsonValue};
use checkpoint_fs::budget::{override_hint, BudgetPolicy};
use checkpoint_fs::error::budget_exceeded;
use checkpoint_fs::{ByteBudget, PlatformRootedDir};

use crate::{slice12, RecoverError};

/// One discovered record row: the `{id, ts, lanes, record}` shape.
#[derive(Debug, Clone)]
pub struct RecordRow {
    pub id: String,
    /// `record.ts`, kept as a JSON value for `String(ts)` rendering. `None`
    /// = the key is ABSENT (ECMAScript `undefined`); JSON `null` stays
    /// `Some(JsonValue::Null)` — the two render differently (`"undefined"`
    /// vs `"null"`) and `??` treats both as missing.
    pub ts: Option<JsonValue>,
    /// `Object.keys(record.lanes ?? {})`.
    pub lanes: Vec<String>,
    pub record: JsonObject,
}

/// One unreadable, corrupt, unverified, or malformed record (or unreadable
/// 2-hex shard) observed while scanning `records/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamagedRecord {
    /// The 64-hex record id when the filename was record-shaped; `None` for an
    /// unreadable shard or a malformed `.json` filename.
    pub id: Option<String>,
    /// Store-relative path, e.g. `records/aa/<id>.json` or `records/ee`.
    pub rel_path: String,
    /// Typed refusal or OS failure explaining why the entry could not be used.
    pub error: String,
}

impl fmt::Display for DamagedRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.id {
            Some(id) => write!(
                f,
                "damaged: {} ({}): {}",
                slice12(id),
                self.rel_path,
                self.error
            ),
            None => write!(f, "damaged: {}: {}", self.rel_path, self.error),
        }
    }
}

/// One non-record-shaped stray entry (for example `records/.DS_Store` or a
/// non-`.json` file inside a shard) skipped without failing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedEntry {
    pub rel_path: String,
    pub reason: String,
}

impl fmt::Display for SkippedEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "skipped: {}: {}", self.rel_path, self.reason)
    }
}

/// Maximum number of individual `skipped:` stray-entry lines retained and
/// printed before summarizing the remaining count.
pub const MAX_SKIPPED_SHOWN: usize = 10;

/// Complete result of a resilient `records/` scan (`--list`).
#[derive(Debug, Clone, Default)]
pub struct RecordListing {
    /// Verified healthy records, sorted stably by `String(ts)`.
    pub rows: Vec<RecordRow>,
    /// Non-fatal warnings for healthy records that remain recoverable despite
    /// a layout issue (such as a valid record filed in the wrong shard),
    /// sorted deterministically.
    pub warnings: Vec<String>,
    /// Unreadable, corrupt, unverified, or wrong-filename records and
    /// unreadable 2-hex shards, sorted by `rel_path`.
    pub damaged: Vec<DamagedRecord>,
    /// Up to [`MAX_SKIPPED_SHOWN`] lexicographically first non-record-shaped
    /// stray entries skipped without failing.
    pub skipped: Vec<SkippedEntry>,
    /// Total number of stray entries skipped (may exceed `skipped.len()`).
    pub skipped_total: usize,
}

/// Bounded, deterministic collector of skipped stray entries: keeps the
/// lexicographically first [`MAX_SKIPPED_SHOWN`] entries plus the total count
/// so huge stray directories never flood stderr or retain unbounded strings.
#[derive(Debug, Clone, Default)]
pub(super) struct SkippedCollector {
    shown: Vec<SkippedEntry>,
    total: usize,
}

impl SkippedCollector {
    pub(super) fn push(&mut self, rel_path: String, reason: impl Into<String>) {
        self.total += 1;
        let entry = SkippedEntry {
            rel_path,
            reason: reason.into(),
        };
        if self.shown.len() < MAX_SKIPPED_SHOWN {
            self.shown.push(entry);
            self.shown.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        } else if entry.rel_path < self.shown[MAX_SKIPPED_SHOWN - 1].rel_path {
            self.shown[MAX_SKIPPED_SHOWN - 1] = entry;
            self.shown.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        }
    }

    pub(super) fn into_parts(self) -> (Vec<SkippedEntry>, usize) {
        (self.shown, self.total)
    }

    pub(super) fn into_lines(self) -> Vec<String> {
        let mut lines: Vec<String> = self.shown.iter().map(ToString::to_string).collect();
        if self.total > self.shown.len() {
            let omitted = self.total - self.shown.len();
            lines.push(format!(
                "skipped: ... and {omitted} more stray entries ({} skipped in total)",
                self.total
            ));
        }
        lines
    }
}

/// Render bounded `skipped:` stray-entry lines for stderr (first
/// [`MAX_SKIPPED_SHOWN`] plus a count line when more were skipped).
pub fn render_skipped(skipped: &[SkippedEntry], total: usize) -> String {
    let mut out = String::new();
    for entry in skipped {
        out.push_str(&format!("{entry}\n"));
    }
    if total > skipped.len() {
        let omitted = total - skipped.len();
        out.push_str(&format!(
            "skipped: ... and {omitted} more stray entries ({total} skipped in total)\n"
        ));
    }
    out
}

/// Result of resolving `--ref <reference>`: the verified record plus any
/// stderr warnings collected while scanning for a prefix.
#[derive(Debug, Clone)]
pub struct ResolvedRecord {
    pub row: RecordRow,
    pub warnings: Vec<String>,
}

/// `String(value)` for the JSON value model — the rendering the script's
/// template literals and sort key rely on.
///
/// `Array` joins its elements' renderings with `,` and `Object` renders
/// `[object Object]`: ECMAScript `String()` does exactly that (with `null` inside an
/// array rendering as the empty string — a fidelity this model does not
/// need, since minted `ts` values are ISO strings; non-contractual edge).
pub fn js_display(value: Option<&JsonValue>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(JsonValue::Null) => "null".to_string(),
        Some(JsonValue::Bool(b)) => b.to_string(),
        Some(JsonValue::Int(n)) => n.to_string(),
        Some(JsonValue::ApiNumber(n)) => checkpoint_format::parse::js_number_to_string(n.get()),
        Some(JsonValue::Str(s)) => s.clone(),
        Some(JsonValue::Array(entries)) => entries
            .iter()
            .map(|entry| js_display(Some(entry)))
            .collect::<Vec<_>>()
            .join(","),
        Some(JsonValue::Object(_)) => "[object Object]".to_string(),
    }
}

/// The error message for a failed fs call: `<ERRNO>: <uv_strerror>,
/// <op> '<path>'` (`ENOENT: no such file or directory, open '/x'`).
///
/// The errno SPELLING comes from `checkpoint-format`'s one table (the
/// cannot-tell vocabulary law). The message BODY is libuv's `uv_strerror`;
/// the Linux errnos this tool can realistically meet are tabled byte-exact,
/// and anything else degrades to the Rust message (classified:
/// non-contractual implementation detail — the path and the code, the parts
/// a reader acts on, are always exact).
pub fn node_fs_error(op: &str, err: &io::Error, path: &Path) -> String {
    node_fs_message(
        &checkpoint_format::os_code(err),
        &err.to_string(),
        op,
        &path.display().to_string(),
    )
}

/// [`node_fs_error`] with the errno spelling already in hand — the shared
/// crates report raw OS failures as [`ErrorKind::Io`] with the errno
/// spelling as `code` (C8), so a store-side failure through the rooted
/// authority renders the same message the raw-io path did.
fn node_fs_message(code: &str, detail: &str, op: &str, path: &str) -> String {
    let desc = match code {
        "ENOENT" => "no such file or directory",
        "EACCES" => "permission denied",
        "EPERM" => "operation not permitted",
        "EEXIST" => "file already exists",
        "ENOTDIR" => "not a directory",
        "EISDIR" => "illegal operation on a directory",
        "ELOOP" => "too many levels of symbolic links",
        "ENAMETOOLONG" => "name too long",
        "ENOTEMPTY" => "directory not empty",
        "ENOSPC" => "no space left on device",
        "EROFS" => "read-only file system",
        _ => return format!("{code}: {detail}, {op} '{path}'"),
    };
    format!("{code}: {desc}, {op} '{path}'")
}

/// The message for a store member that vanished between enumeration and
/// read (R3): this is a failed `open`/`read`, so the answer is
/// the ENOENT spelling, not silence.
fn absent_member_error(op: &str, path: &str) -> RecoverError {
    RecoverError::new(node_fs_message("ENOENT", "", op, path))
}

/// Flatten a store-read failure from the rooted authority to the contract
/// message. Raw OS failures ([`ErrorKind::Io`]) render their `op`/
/// errno spelling byte-exactly; typed refusals (`fs/type-mismatch` for a
/// symlink met under no-follow, `fs/budget-exceeded`, `fs/path-invalid`)
/// flatten to their display text — a naive reader has no analog for a contained
/// hostile store (classified: contract-compatible safety correction, same
/// exit path 1). A budget refusal additionally NAMES its safe operator
/// override.
fn fs_read_error(err: &CheckpointError, op: &str, path: &str) -> RecoverError {
    if err.kind == ErrorKind::Io {
        return RecoverError::new(node_fs_message(err.code, &err.message, op, path));
    }
    if err.code == "fs/budget-exceeded" {
        let role = err
            .detail
            .get("role")
            .and_then(JsonValue::as_str)
            .unwrap_or("record");
        return RecoverError::over_budget(format!("{err}; {}", override_hint(role)));
    }
    RecoverError::new(err.to_string())
}

/// A 2-lowercase-hex shard directory name (`00`..`ff`).
fn is_hex_shard(name: &str) -> bool {
    name.len() == 2
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// A 64-lowercase-hex content address — the shape of a record id and of a
/// blob hash (both are filed under `<2-hex>/<64-hex>`; the
/// engine's ids and object names are sha256 hex). Derived here, not shared
/// with the engine.
fn is_hex_address(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Validate a content-address component BEFORE any path is built from it
/// (the containment correction's other half: a malformed id/hash —
/// separators, `..`, traversal, wrong charset or length — is a typed
/// refusal, never a pathname traversal attempt). A naive reader would join the
/// string blindly; on a minted store every id/hash is 64 lowercase hex, so
/// this refusal is unreachable on honest input (format-locked), and on
/// hostile input it fires before the store is touched at the derived path.
fn require_address(kind: &str, value: &str) -> Result<(), RecoverError> {
    if is_hex_address(value) {
        return Ok(());
    }
    Err(RecoverError::new(format!(
        "recover/bad-content-address: {kind} {value:?} is not a 64-lowercase-hex \
         content address — refused before any store path was constructed"
    )))
}

/// The operation-wide traversal budget: ONE
/// tracker shared across the whole record walk — directories visited,
/// entries examined, accepted records, cumulative retained record bytes —
/// so a hostile store cannot defeat a PER-DIRECTORY bound by sharding the
/// damage across many small directories. Every step checks its calibrated
/// GLOBAL role (`walk-dirs` / `walk-entries` / `walk-records` /
/// `walk-record-bytes`); the refusal is `fs/budget-exceeded`-shaped, names
/// the exhausted global role, and carries the operator override hint.
struct WalkTracker {
    dirs: u64,
    entries: u64,
    records: u64,
    record_bytes: u64,
    dirs_budget: ByteBudget,
    entries_budget: ByteBudget,
    records_budget: ByteBudget,
    record_bytes_budget: ByteBudget,
}

impl WalkTracker {
    fn new(policy: &BudgetPolicy) -> WalkTracker {
        WalkTracker {
            dirs: 0,
            entries: 0,
            records: 0,
            record_bytes: 0,
            dirs_budget: policy.apply(ByteBudget::WALK_DIRS),
            entries_budget: policy.apply(ByteBudget::WALK_ENTRIES),
            records_budget: policy.apply(ByteBudget::WALK_RECORDS),
            record_bytes_budget: policy.apply(ByteBudget::WALK_RECORD_BYTES),
        }
    }

    /// One counter step against its global role. Over the limit is the
    /// typed refusal; `fs_read_error` appends the operator override hint.
    fn step(
        counter: &mut u64,
        by: u64,
        budget: ByteBudget,
        display: &str,
    ) -> Result<(), RecoverError> {
        *counter += by;
        if *counter > budget.bytes {
            let err = budget_exceeded(display, budget.role, *counter, budget.bytes);
            return Err(fs_read_error(&err, "scandir", display));
        }
        Ok(())
    }

    /// A directory entered by the walk.
    fn visit_dir(&mut self, display: &str) -> Result<(), RecoverError> {
        Self::step(&mut self.dirs, 1, self.dirs_budget, display)
    }

    /// Entries examined from one directory's listing (the per-directory
    /// `dir-entries` bound already applied to the listing itself; this is
    /// the GLOBAL count across every directory the walk touches).
    fn examine_entries(&mut self, count: usize, display: &str) -> Result<(), RecoverError> {
        Self::step(
            &mut self.entries,
            count as u64,
            self.entries_budget,
            display,
        )
    }

    /// One record accepted (read, parsed, retained): count AND cumulative
    /// retained bytes.
    fn accept_record(&mut self, bytes: usize, display: &str) -> Result<(), RecoverError> {
        Self::step(&mut self.records, 1, self.records_budget, display)?;
        Self::step(
            &mut self.record_bytes,
            bytes as u64,
            self.record_bytes_budget,
            display,
        )
    }
}

/// The store under rooted filesystem authority: one `PlatformRootedDir` handle,
/// acquired once at [`StoreRoot::open`] and carried through record
/// discovery, record reads, manifest reads, and blob reads. `display` is
/// the operator-supplied path kept ONLY for byte-exact error
/// rendering — no access ever goes through it.
pub struct StoreRoot {
    root: PlatformRootedDir,
    display: PathBuf,
    /// The store's packs, loaded on the first loose miss (an independent
    /// implementation: see `pack.rs`).
    packs: std::sync::OnceLock<Vec<crate::pack::LoadedPack>>,
}

impl StoreRoot {
    /// Acquire the store root (FS-THREAT-MODEL §4: the one ambient path
    /// resolution; a symlinked `--store` itself resolves exactly as the
    /// `path.resolve` + open would — everything after is
    /// handle-relative). A failure renders as the named
    /// `cannot read <records>: …` error: `listRecords`' readdir of
    /// `<store>/records` is the script's first store touch on BOTH the
    /// `--list` and the recover path, so every acquisition failure lands
    /// there.
    pub fn open(store: &Path) -> Result<StoreRoot, RecoverError> {
        match PlatformRootedDir::open(store) {
            Ok(root) => Ok(StoreRoot {
                root,
                display: store.to_path_buf(),
                packs: std::sync::OnceLock::new(),
            }),
            Err(err) => Err(cannot_read_records(store, &err)),
        }
    }

    /// The rooted store handle itself, for identity comparison by the
    /// output-side authority (the source/output relationship is
    /// revalidated by handle identity, not path strings).
    pub fn handle(&self) -> &PlatformRootedDir {
        &self.root
    }

    /// Read a FILES-LANE MANIFEST blob and REFUSE it unless the bytes hash
    /// to the name it is filed under (`BLOB CORRUPT: …` preserved). The
    /// manifest is parsed whole by the script (`JSON.parse` over the
    /// slurp), so a bounded whole-file read under the calibrated
    /// `files-manifest` role budget buys the same thing the script had —
    /// minus the unbounded allocation (the role is operator-raisable,
    /// never disabled).
    pub fn read_manifest(
        &self,
        policy: &BudgetPolicy,
        hash: &str,
    ) -> Result<Vec<u8>, RecoverError> {
        self.read_manifest_within(policy.apply(ByteBudget::FILES_MANIFEST), hash)
    }

    pub(crate) fn read_manifest_within(
        &self,
        budget: ByteBudget,
        hash: &str,
    ) -> Result<Vec<u8>, RecoverError> {
        require_address("manifest hash", hash)?;
        let rel = blob_rel(hash);
        let display = self.blob_display(hash);
        let manifest_cap = budget.bytes;
        let bytes = match self.root.read_file_bounded(&rel, budget) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                return match self.packed(hash, manifest_cap)? {
                    Some(bytes) => Ok(bytes),
                    None => Err(absent_member_error("open", &display)),
                }
            }
            Err(err) => return Err(fs_read_error(&err, "open", &display)),
        };
        let actual = sha256_hex(&bytes);
        if actual != hash {
            // A damaged loose copy never hides a good packed one.
            if let Ok(Some(bytes)) = self.packed(hash, manifest_cap) {
                return Ok(bytes);
            }
            return Err(blob_corrupt(hash, &actual));
        }
        Ok(bytes)
    }

    /// Read a CONTENT blob and REFUSE it unless the bytes hash to the name
    /// it is filed under (MUTANT:recover-serves-unverified-bytes). The read
    /// streams under the calibrated `files-content` role budget
    /// (`checkpoint_fs` reads through the no-follow handle, refusing BEFORE
    /// a byte moves when the file is over budget); the sink hashes as the
    /// bytes pass — the same one-pass bounded streaming hash
    /// `hash_file_streaming` performs — while collecting, because recovery
    /// exists to hand the bytes back.
    pub fn read_blob(&self, policy: &BudgetPolicy, hash: &str) -> Result<Vec<u8>, RecoverError> {
        self.read_blob_budget(hash, policy.apply(ByteBudget::FILES_CONTENT))
    }

    pub(crate) fn read_blob_budget(
        &self,
        hash: &str,
        budget: ByteBudget,
    ) -> Result<Vec<u8>, RecoverError> {
        require_address("blob hash", hash)?;
        let rel = blob_rel(hash);
        let display = self.blob_display(hash);
        let mut sink = CollectHashSink::default();
        let content_cap = budget.bytes;
        match self.root.stream_file(&rel, budget, &mut sink) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return match self.packed(hash, content_cap)? {
                    Some(bytes) => Ok(bytes),
                    None => Err(absent_member_error("open", &display)),
                }
            }
            Err(err) => return Err(fs_read_error(&err, "open", &display)),
        }
        let (bytes, actual) = sink.finish();
        if actual != hash {
            // A damaged loose copy never hides a good packed one.
            if let Ok(Some(bytes)) = self.packed(hash, content_cap) {
                return Ok(bytes);
            }
            return Err(blob_corrupt(hash, &actual));
        }
        Ok(bytes)
    }

    /// The packed copy of `hash`, if any pack holds one that verifies:
    /// `Ok(None)` = in no pack (the caller keeps the loose miss it had);
    /// a copy that is present but wrong is `BLOB CORRUPT`, never served.
    fn packed(&self, hash: &str, cap: u64) -> Result<Option<Vec<u8>>, RecoverError> {
        use crate::pack::{load_packs, read_packed, Packed};
        let packs = self.packs.get_or_init(|| load_packs(&self.root));
        match read_packed(packs, hash, cap) {
            Packed::NotFound => Ok(None),
            Packed::Found(bytes) => Ok(Some(bytes)),
            Packed::Corrupt(actual) => Err(blob_corrupt(hash, &actual)),
            Packed::TooLarge(len) => Err(RecoverError::over_budget(format!(
                "packed blob {hash} is {len} bytes, over the {cap}-byte read budget"
            ))),
        }
    }

    /// `<store>/objects/<hash[..2]>/<hash>` as a DISPLAY string, for error
    /// messages only — access goes through the rooted handle at
    /// [`blob_rel`]. The script spells the same join
    /// (`path.join(store, "objects", hash.slice(0, 2), hash)`); `hash` is
    /// always a validated 64-hex address here, so the slice needs no
    /// clamping.
    fn blob_display(&self, hash: &str) -> String {
        format!("{}/{}", self.display.display(), blob_rel(hash))
    }
}

/// `objects/<hash[..2]>/<hash>` — the relative path under the store root.
fn blob_rel(hash: &str) -> String {
    format!("objects/{}/{hash}", &hash[..2])
}

/// The `BLOB CORRUPT` refusal, message preserved byte-exactly from the
/// script.
fn blob_corrupt(hash: &str, actual: &str) -> RecoverError {
    RecoverError::new(format!("BLOB CORRUPT: {hash} hashes to {actual}"))
}

/// The named error for an unreadable store/records tree
/// `cannot read <records>: <node fs message>`.
fn cannot_read_records(store: &Path, err: &CheckpointError) -> RecoverError {
    let records_dir = format!("{}/records", store.display());
    let detail = match err.kind {
        ErrorKind::Io => node_fs_message(err.code, &err.message, "scandir", &records_dir),
        _ => err.to_string(),
    };
    RecoverError::new(format!("cannot read {records_dir}: {detail}"))
}

/// The streaming sink behind [`StoreRoot::read_blob`]: collects the bytes
/// (recovery must return them) and hashes them in the same pass.
struct CollectHashSink {
    bytes: Vec<u8>,
    hasher: sha2::Sha256,
}

impl Default for CollectHashSink {
    fn default() -> Self {
        use sha2::Digest;
        CollectHashSink {
            bytes: Vec::new(),
            hasher: sha2::Sha256::new(),
        }
    }
}

impl CollectHashSink {
    fn finish(self) -> (Vec<u8>, String) {
        use sha2::Digest;
        let digest = self.hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        (self.bytes, hex)
    }
}

impl io::Write for CollectHashSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use sha2::Digest;
        self.hasher.update(buf);
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn row_from_object(id: &str, record: &JsonObject) -> RecordRow {
    let ts = record.get("ts").cloned();
    // `Object.keys(record.lanes ?? {})`: an absent or null `lanes` yields no
    // keys. A NON-object lanes (format-locked away) would yield index keys
    // (`Object.keys("ab") === ["0","1"]`); classified non-contractual and
    // answered with no keys here.
    let lanes = record
        .get("lanes")
        .and_then(JsonValue::as_object)
        .map(|lanes| lanes.keys().map(str::to_string).collect())
        .unwrap_or_default();
    RecordRow {
        id: id.to_string(),
        ts,
        lanes,
        record: record.clone(),
    }
}

/// `--list` output: one line per record,
/// `<id12>  <ts|"(no timestamp)">  <lanes comma-joined|"(no lanes)">`.
pub fn render_list(rows: &[RecordRow]) -> String {
    let mut out = String::new();
    for row in rows {
        let ts = match &row.ts {
            None | Some(JsonValue::Null) => "(no timestamp)".to_string(),
            Some(value) => js_display(Some(value)),
        };
        let lanes = if row.lanes.is_empty() {
            "(no lanes)".to_string()
        } else {
            row.lanes.join(",")
        };
        out.push_str(&format!("{}  {ts}  {lanes}\n", slice12(&row.id)));
    }
    out
}

/// Ref resolution: exact id, else UNIQUE prefix. More than one prefix match
/// is a refusal listing every candidate — never a best guess, never the
/// first one found (MUTANT:recover-picks-the-first-ambiguous-match).
pub fn find_record<'a>(
    rows: &'a [RecordRow],
    reference: &str,
) -> Result<&'a RecordRow, RecoverError> {
    if let Some(exact) = rows.iter().find(|row| row.id == reference) {
        return Ok(exact);
    }
    let matches: Vec<&RecordRow> = rows
        .iter()
        .filter(|row| row.id.starts_with(reference))
        .collect();
    match matches.len() {
        0 => Err(RecoverError::new(format!("no record matching {reference}"))),
        1 => Ok(matches[0]),
        n => Err(RecoverError::new(format!(
            "{reference} matches {n} checkpoints: {}",
            matches
                .iter()
                .map(|row| slice12(&row.id))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, ts: Option<JsonValue>, lanes: &[&str]) -> RecordRow {
        let mut record = JsonObject::new();
        if let Some(ts) = &ts {
            record.set("ts", ts.clone());
        }
        let mut lanes_obj = JsonObject::new();
        for lane in lanes {
            lanes_obj.set(*lane, JsonObject::new().into());
        }
        record.set("lanes", lanes_obj.into());
        RecordRow {
            id: id.to_string(),
            ts,
            lanes: lanes.iter().map(|s| s.to_string()).collect(),
            record,
        }
    }

    #[test]
    fn find_record_exact_beats_prefix() {
        let rows = vec![
            row("abcdef012345", None, &[]),
            row("abcdef999999", None, &[]),
        ];
        let found = find_record(&rows, "abcdef012345").unwrap();
        assert_eq!(found.id, "abcdef012345");
    }

    #[test]
    fn find_record_unique_prefix() {
        let rows = vec![
            row("abcdef012345", None, &[]),
            row("bbbbbb999999", None, &[]),
        ];
        let found = find_record(&rows, "abcd").unwrap();
        assert_eq!(found.id, "abcdef012345");
    }

    #[test]
    fn find_record_no_match_message() {
        let rows = vec![row("abcdef012345", None, &[])];
        let err = find_record(&rows, "zz").unwrap_err();
        assert_eq!(err.message, "no record matching zz");
    }

    #[test]
    fn find_record_ambiguous_refusal_lists_candidates() {
        // MUTANT:recover-picks-the-first-ambiguous-match
        let rows = vec![
            row("ab0000011111", None, &[]),
            row("ab0000022222", None, &[]),
            row("cc0000033333", None, &[]),
        ];
        let err = find_record(&rows, "ab").unwrap_err();
        assert_eq!(
            err.message,
            "ab matches 2 checkpoints: ab0000011111, ab0000022222"
        );
    }

    #[test]
    fn list_rows_sort_by_string_ts_and_render_placeholders() {
        let rows = vec![
            row(
                "bbbbbbbbbbbb",
                Some(JsonValue::from("2026-08-21T00:00:01.000Z")),
                &["files"],
            ),
            row(
                "aaaaaaaaaaaa",
                Some(JsonValue::from("2026-08-20T00:00:00.000Z")),
                &[],
            ),
            row("cccccccccccc", None, &["env", "files"]),
        ];
        let mut sorted = rows.clone();
        sorted.sort_by_key(|row| js_display(row.ts.as_ref()));
        // "2026-..." < "2026-..." digit-wise; "undefined" (absent ts) sorts last.
        assert_eq!(sorted[0].id, "aaaaaaaaaaaa");
        assert_eq!(sorted[1].id, "bbbbbbbbbbbb");
        assert_eq!(sorted[2].id, "cccccccccccc");
        let rendered = render_list(&sorted);
        assert_eq!(
            rendered,
            "aaaaaaaaaaaa  2026-08-20T00:00:00.000Z  (no lanes)\n\
             bbbbbbbbbbbb  2026-08-21T00:00:01.000Z  files\n\
             cccccccccccc  (no timestamp)  env,files\n"
        );
    }

    #[test]
    fn js_display_matches_string_coercion() {
        assert_eq!(js_display(None), "undefined");
        assert_eq!(js_display(Some(&JsonValue::Null)), "null");
        assert_eq!(js_display(Some(&JsonValue::Int(42))), "42");
        assert_eq!(js_display(Some(&JsonValue::Bool(true))), "true");
        assert_eq!(js_display(Some(&JsonValue::from("x"))), "x");
        assert_eq!(
            js_display(Some(&JsonValue::Array(vec![1.into(), 2.into()]))),
            "1,2"
        );
    }

    #[test]
    fn hex_address_rule() {
        assert!(is_hex_address(&"a".repeat(64)));
        assert!(is_hex_address(&"0123456789abcdef".repeat(4)));
        assert!(!is_hex_address(&"A".repeat(64)));
        assert!(!is_hex_address(&"g".repeat(64)));
        assert!(!is_hex_address(&"a".repeat(63)));
        assert!(!is_hex_address(""));
        assert!(!is_hex_address(&format!("{}/x", "a".repeat(62))));
        assert!(!is_hex_address(".."));
    }

    #[test]
    fn hex_shard_rule() {
        assert!(is_hex_shard("00"));
        assert!(is_hex_shard("ff"));
        assert!(is_hex_shard("a9"));
        assert!(!is_hex_shard("AA"));
        assert!(!is_hex_shard("a"));
        assert!(!is_hex_shard("aaa"));
        assert!(!is_hex_shard(".DS_Store"));
        assert!(!is_hex_shard(".."));
        assert!(!is_hex_shard(""));
    }
}
