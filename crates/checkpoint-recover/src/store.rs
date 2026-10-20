//! Store-side reads for the recovery tool, derived from `recover.mjs` and
//! the frozen store bytes — independently of `checkpoint-salvage`'s readers
//! (audit correction 7: the record layout, manifest shape, and ref
//! resolution here are ported from the script, not shared with the engine
//! port).
//!
//! On-disk contract (from `recover.mjs:14-17`):
//!   `<store>/records/<2>/<id>.json`   a JSON record naming its lanes
//!   `<store>/objects/<2>/<sha256>`    a blob, named by the sha256 of its
//!                                     bytes
//!
//! CLASSIFICATION (contract-compatible safety correction, Gate 1
//! fourth-audit P0; CL taxonomy — precedent CL-12, the containment
//! correction on manifest entry paths): the script reads the store with
//! plain joins under the operator-supplied `--store` and unbounded
//! whole-file slurps (trust posture "the store is mine"). This port instead
//! acquires the store ONCE through [`StoreRoot::open`]
//! (`checkpoint_fs::PlatformRootedDir`) and reads every member handle-relatively:
//! every intermediate and terminal component is no-follow and type-checked
//! (a symlink ANYWHERE in the store-side path fails typed, never followed),
//! record ids and blob hashes are validated as 64-lowercase-hex BEFORE any
//! path is constructed, and every read runs under a calibrated F-6 role
//! budget (`record` / `files-manifest` / `files-content`,
//! `checkpoint-fs/src/budget.rs`). Honest stores read byte-identically — the
//! parity harness proves it.

use std::io;
use std::path::{Path, PathBuf};

use checkpoint_format::{
    parse_json_bytes, sha256_hex, CheckpointError, ErrorKind, JsonObject, JsonValue,
};
use checkpoint_fs::budget::{override_hint, BudgetPolicy};
use checkpoint_fs::error::budget_exceeded;
use checkpoint_fs::{ByteBudget, PlatformRootedDir};

use crate::{slice12, RecoverError};

/// One discovered record row, mirroring the `{id, ts, lanes, record}` shape
/// `recover.mjs:listRecords` pushes.
#[derive(Debug, Clone)]
pub struct RecordRow {
    pub id: String,
    /// `record.ts`, kept as a JSON value for `String(ts)` rendering. `None`
    /// = the key is ABSENT (JS `undefined`); JSON `null` stays
    /// `Some(JsonValue::Null)` — the two render differently (`"undefined"`
    /// vs `"null"`) and `??` treats both as missing.
    pub ts: Option<JsonValue>,
    /// `Object.keys(record.lanes ?? {})`.
    pub lanes: Vec<String>,
    pub record: JsonObject,
}

/// `String(value)` for the JSON value model — the rendering the script's
/// template literals and sort key rely on.
///
/// `Array` joins its elements' renderings with `,` and `Object` renders
/// `[object Object]`: JS `String()` does exactly that (with `null` inside an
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

/// Node's `error.message` for a failed fs call: `<ERRNO>: <uv_strerror>,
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
/// crates report raw OS failures as [`ErrorKind::Io`] with the Node errno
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
/// read (R3): the JS meets this as a failed `open`/`read`, so the answer is
/// the ENOENT spelling, not silence.
fn absent_member_error(op: &str, path: &str) -> RecoverError {
    RecoverError::new(node_fs_message("ENOENT", "", op, path))
}

/// Flatten a store-read failure from the rooted authority to the contract
/// message. Raw OS failures ([`ErrorKind::Io`]) render their Node `op`/
/// errno spelling byte-exactly; typed refusals (`fs/type-mismatch` for a
/// symlink met under no-follow, `fs/budget-exceeded`, `fs/path-invalid`)
/// flatten to their display text — the JS has no analog for a contained
/// hostile store (classified: contract-compatible safety correction, same
/// exit path 1). A budget refusal additionally NAMES its safe operator
/// override, mirroring checkpoint-salvage's refusal text (F-6).
fn fs_read_error(err: &CheckpointError, op: &str, path: &str) -> RecoverError {
    if err.kind == ErrorKind::Io {
        return RecoverError::new(node_fs_message(err.code, &err.message, op, path));
    }
    let mut message = err.to_string();
    if err.code == "fs/budget-exceeded" {
        let role = err
            .detail
            .get("role")
            .and_then(JsonValue::as_str)
            .unwrap_or("record");
        message = format!("{message}; {}", override_hint(role));
    }
    RecoverError::new(message)
}

/// A 64-lowercase-hex content address — the shape of a record id and of a
/// blob hash (`recover.mjs` files both under `<2-hex>/<64-hex>`; the
/// engine's ids and object names are sha256 hex). Derived here, not shared
/// with checkpoint-salvage's copy (audit correction 7).
fn is_hex_address(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Validate a content-address component BEFORE any path is built from it
/// (the containment correction's other half: a malformed id/hash —
/// separators, `..`, traversal, wrong charset or length — is a typed
/// refusal, never a pathname traversal attempt). The JS would join the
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

/// The operation-wide traversal budget (Gate 1 sixth-audit BLOCKER 2): ONE
/// tracker shared across the whole record walk — directories visited,
/// entries examined, accepted records, cumulative retained record bytes —
/// so a hostile store cannot defeat a PER-DIRECTORY bound by sharding the
/// damage across many small directories. Every step checks its calibrated
/// GLOBAL role (`walk-dirs` / `walk-entries` / `walk-records` /
/// `walk-record-bytes`); the refusal is `fs/budget-exceeded`-shaped, names
/// the exhausted global role, and carries the F-6 operator override hint.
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
/// the operator-supplied path kept ONLY for byte-exact Node-style error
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
    /// JS `path.resolve` + open would — everything after is
    /// handle-relative). A failure renders as the script's named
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
    /// output-side authority (CL-19: the source/output relationship is
    /// revalidated by handle identity, not path strings).
    pub fn handle(&self) -> &PlatformRootedDir {
        &self.root
    }

    /// `<store>/records` walk, mirroring `listRecords` in the script:
    ///
    /// - An UNREADABLE records directory is a named error
    ///   (`cannot read <dir>: <node fs message>`) that propagates — never
    ///   "store has no checkpoints" (the one answer a person running a
    ///   recovery tool cannot check). A records directory that is not a
    ///   real directory (symlink, file) is the typed `fs/*` refusal of the
    ///   containment correction instead — same exit path.
    /// - Shard and file enumeration keep the OS read order, like `readdir`
    ///   (both sides are thin wrappers over `getdents`; ties in the
    ///   timestamp sort then break identically), bounded per directory by
    ///   the calibrated `dir-entries` role budget (F-6 operator-raisable).
    /// - Entries not ending in `.json` are skipped; the id is the filename
    ///   minus `.json`, validated as a content address before the record
    ///   path is constructed.
    /// - Each record reads under the calibrated `record` role budget
    ///   (operator-raisable, F-6).
    /// - Rows are stably sorted by `String(ts).localeCompare(String(b.ts))`.
    ///   CLASSIFICATION (non-contractual implementation detail): code-unit
    ///   ordering is used for the ICU `localeCompare`. For the fixed-width
    ///   ASCII ISO-8601 timestamps the engine mints, every comparison
    ///   reaches a digit-vs-digit position where ICU and code-unit order
    ///   agree; exotic `ts` values (non-ASCII) could order differently.
    pub fn list_records(&self, policy: &BudgetPolicy) -> Result<Vec<RecordRow>, RecoverError> {
        let records_dir = format!("{}/records", self.display.display());
        // Enumeration is cardinality-bounded under the calibrated
        // `dir-entries` role PER DIRECTORY, and the walk as a whole is
        // bounded by ONE operation-wide tracker (`walk-*` roles): a hostile
        // store cannot hand back an unbounded listing, and cannot defeat
        // the bound by sharding it across many directories.
        let mut walk = WalkTracker::new(policy);
        let dir_budget = policy.apply(ByteBudget::DIR_ENTRIES);
        let shards = match self.root.read_dir_bounded("records", dir_budget) {
            Ok(Some(shards)) => shards,
            // records/ absent (or vanished): the script's readdir fails
            // ENOENT and the named error propagates.
            Ok(None) => return Err(absent_member_error("scandir", &records_dir)),
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(cannot_read_records(&self.display, &err))
            }
            // A symlinked or non-directory records/ fails typed, never
            // followed (containment correction).
            Err(err) => return Err(fs_read_error(&err, "scandir", &records_dir)),
        };
        walk.visit_dir(&records_dir)?;
        walk.examine_entries(shards.len(), &records_dir)?;
        let mut rows = Vec::new();
        for shard in shards {
            // Node decodes filenames lossily to UTF-8; `to_string_lossy`
            // matches that (non-contractual edge: invalid-UTF-8 names).
            let shard_name = shard.name.to_string_lossy().into_owned();
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            let files = match self.root.read_dir_bounded(&shard_rel, dir_budget) {
                Ok(Some(files)) => files,
                // Vanished between the two readdirs (R3): the JS meets
                // ENOENT from the inner readdir, uncaught.
                Ok(None) => return Err(absent_member_error("scandir", &shard_display)),
                // A non-directory shard entry fails the inner readdir in JS
                // with ENOTDIR, uncaught; under the containment correction
                // the no-follow walk answers typed (`fs/type-mismatch`,
                // covering both the ENOTDIR and the hostile-symlink cases),
                // same exit path.
                Err(err) => return Err(fs_read_error(&err, "scandir", &shard_display)),
            };
            walk.visit_dir(&shard_display)?;
            walk.examine_entries(files.len(), &shard_display)?;
            for file in files {
                let name = file.name.to_string_lossy().into_owned();
                if !name.ends_with(".json") {
                    continue;
                }
                let id = &name[..name.len() - 5];
                // Address shape BEFORE path construction (see
                // `require_address`).
                require_address("record id", id)?;
                let record_rel = format!("{shard_rel}/{name}");
                let record_display = format!("{shard_display}/{name}");
                let bytes = match self
                    .root
                    .read_file_bounded(&record_rel, policy.apply(ByteBudget::RECORD))
                {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => return Err(absent_member_error("read", &record_display)),
                    Err(err) => return Err(fs_read_error(&err, "read", &record_display)),
                };
                // CLASSIFICATION (contract-compatible correction, format-locked):
                // the script's permissive `JSON.parse` is answered by the
                // campaign's restricted-value-model parser (`checkpoint-format`),
                // which refuses floats, lone surrogates, invalid UTF-8, and depth
                // past 1024 — inputs no engine-minted record contains. The JS
                // failure for malformed JSON is an uncaught SyntaxError (exit 1,
                // no receipt); the refusal here takes the same exit path with a
                // typed `json/*` spelling.
                let value =
                    parse_json_bytes(&bytes).map_err(|err| RecoverError::new(err.to_string()))?;
                // Accepted: the record counts against the operation-wide
                // totals (count + retained bytes) BEFORE it joins the rows.
                walk.accept_record(bytes.len(), &record_display)?;
                rows.push(record_row(id, value)?);
            }
        }
        // `Array.prototype.sort` has been stable since ES2019; `sort_by_key` is a
        // stable Rust sort, so equal keys keep the read order on both sides.
        rows.sort_by_key(|row| js_display(row.ts.as_ref()));
        Ok(rows)
    }

    /// Read a FILES-LANE MANIFEST blob and REFUSE it unless the bytes hash
    /// to the name it is filed under (`BLOB CORRUPT: …` preserved). The
    /// manifest is parsed whole by the script (`JSON.parse` over the
    /// slurp), so a bounded whole-file read under the calibrated
    /// `files-manifest` role budget buys the same thing the script had —
    /// minus the unbounded allocation (F-6: the role is operator-raisable,
    /// never disabled).
    pub fn read_manifest(
        &self,
        policy: &BudgetPolicy,
        hash: &str,
    ) -> Result<Vec<u8>, RecoverError> {
        require_address("manifest hash", hash)?;
        let rel = blob_rel(hash);
        let display = self.blob_display(hash);
        let manifest_cap = policy.apply(ByteBudget::FILES_MANIFEST).bytes;
        let bytes = match self
            .root
            .read_file_bounded(&rel, policy.apply(ByteBudget::FILES_MANIFEST))
        {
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
        require_address("blob hash", hash)?;
        let rel = blob_rel(hash);
        let display = self.blob_display(hash);
        let mut sink = CollectHashSink::default();
        let content_cap = policy.apply(ByteBudget::FILES_CONTENT).bytes;
        match self
            .root
            .stream_file(&rel, policy.apply(ByteBudget::FILES_CONTENT), &mut sink)
        {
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
            Packed::TooLarge(len) => Err(RecoverError::new(format!(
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
/// script (`recover.mjs:80`).
fn blob_corrupt(hash: &str, actual: &str) -> RecoverError {
    RecoverError::new(format!("BLOB CORRUPT: {hash} hashes to {actual}"))
}

/// The named error for an unreadable store/records tree
/// (`recover.mjs:93`): `cannot read <records>: <node fs message>`.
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

/// The `{id, ts, lanes, record}` row for one parsed record file.
fn record_row(id: &str, value: JsonValue) -> Result<RecordRow, RecoverError> {
    match value {
        // JS `record.ts` on null throws `Cannot read properties of null
        // (reading 'ts')`, uncaught — mirror the message, same exit path.
        JsonValue::Null => Err(RecoverError::new(
            "Cannot read properties of null (reading 'ts')",
        )),
        // A non-object, non-null record (array, string, number) reads `ts`
        // and `lanes` as undefined in JS; treat it as an empty object.
        // (Format-locked edge: minted records are objects.)
        JsonValue::Object(record) => Ok(row_from_object(id, &record)),
        _ => Ok(RecordRow {
            id: id.to_string(),
            ts: None,
            lanes: Vec::new(),
            record: JsonObject::new(),
        }),
    }
}

fn row_from_object(id: &str, record: &JsonObject) -> RecordRow {
    let ts = record.get("ts").cloned();
    // `Object.keys(record.lanes ?? {})`: an absent or null `lanes` yields no
    // keys. A NON-object lanes (format-locked away) would yield index keys in
    // JS (`Object.keys("ab") === ["0","1"]`); classified non-contractual and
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
}
