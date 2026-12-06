//! HeadStore — the WRITE half of head handling. The read-pure nucleus lives
//! in checkpoint-history's [`checkpoint_history::heads::HeadStoreReader`];
//! this module owns every mutation.
//!
//! The law:
//!
//! - A head is a named pointer at a checkpoint (`{name, checkpoint_id,
//!   promoted, forked_from, created_at, updated_at}`, plus
//!   `previous_checkpoint_id` + `last_move_reason` after a move); records
//!   are immutable, NAMES move. Bytes are canonical JSON; filename =
//!   `encodeURIComponent(name) + ".json"` (the format crate's pinned
//!   mapping, reused here — never reimplemented).
//! - Name law on EVERY entry point through
//!   [`checkpoint_format::heads::head_filename`] (which asserts first):
//!   `^[A-Za-z0-9][A-Za-z0-9._/-]{0,127}$`, no `//`, no `..`, no trailing
//!   `/`; default head `main`.
//! - `create` refuses `head/exists`; `move` re-points adding
//!   `previous_checkpoint_id` + `last_move_reason` + `updated_at`;
//!   `set_promoted` stamps only; `delete` is a plain force-rm of the ONE
//!   file — the verbs journal around it, never this store;
//!   `set_current` refuses `head/missing` when the named head is absent.
//! - `exists` distinguishes ENOENT from EVERY other error by PROBING THE
//!   READ (a plain read, not lstat): an unreadable head must answer
//!   cannot-tell, because `create` proceeds when `exists` says false while
//!   the durable rename needs no read permission to clobber the target
//!   ("the rescue eats the rescue"). A metadata-only probe
//!   would answer `false` for a chmod-000 file and destroy it.
//! - `current`: ENOENT → `Ok(None)` ("no pointer yet"); any other error
//!   propagates (never reads as "no current head").
//!
//! # Composition with the lock
//!
//! `HeadStore` takes NO lock inside itself — every mutating VERB
//! wraps its whole body in the store lock, and HeadStore is a
//! library the verbs call. Callers run
//! mutations under [`crate::lock::with_lock`] (see the integration tests
//! for the composed shape). Reads stay lock-free.
//!
//! # Durable-write discipline
//!
//! Head and current-pointer publication flows through
//! `crate::record::durable_write_via_tmp_verified`: staging under the
//! rooted authority's `tmp/`, exclusive create, file fsync, promote rename,
//! destination-dir fsync — WITH a content expectation whose sha256 is
//! computed from the bytes BEFORE staging, so each receipt certifies the
//! promoted bytes at the final name. Deletion unlinks through a held
//! `heads/` handle and syncs that directory before the journal can advance.
//!
//! # Notes
//!
//! - **read validation**: a non-object head file
//!   refuses typed `head/bad-shape`. Unknown extra fields ARE
//!   preserved verbatim through moves/promotions, exactly like an object
//!   spread.
//! - **current() typing**: [`checkpoint_format::heads::decode_current_head`]
//!   refuses `head/bad-shape` when the stored name is not a string, rather
//!   than handing back garbage.
//!
//! # Crash seams
//!
//! None inside head handling itself (the verb-owned seams
//! `save:head-moved-journal-unwritten` and
//! `rewound-save:rescue-created-head-unmoved` live around head calls).

use checkpoint_format::error::refusal;
use checkpoint_format::heads::{decode_current_head, decode_head, head_filename};
use checkpoint_format::layout::CURRENT_HEAD_FILE;
use checkpoint_format::{
    canonical_bytes, parse_json, CheckpointError, JsonObject, JsonValue, RecordId,
};
use checkpoint_fs::ByteBudget;

use crate::publish::Publisher;

pub use checkpoint_format::heads::DEFAULT_HEAD as DEFAULT_HEAD_NAME;

/// Read budget for one head file (role policy, §8).
const HEAD_BUDGET: ByteBudget = ByteBudget::HEAD;

fn workspace_mismatch(name: &str, other: &str) -> CheckpointError {
    refusal(
        "head/workspace-mismatch",
        format!("head {name} belongs to workspace {other}"),
        JsonObject::from([
            ("name", JsonValue::from(name)),
            ("workspace", JsonValue::from(other)),
        ]),
    )
}

fn bad_head_shape(field: &str, expected: &str) -> CheckpointError {
    refusal(
        "head/bad-shape",
        format!("head field {field:?} must be {expected}"),
        JsonObject::from([
            ("field", JsonValue::from(field)),
            ("expected", JsonValue::from(expected)),
        ]),
    )
}

/// Options of [`HeadStore::create`] — the destructured third argument of
/// `create(name, checkpointId, {promoted = false, forkedFrom = null})`.
#[derive(Debug, Clone, Default)]
pub struct CreateOptions<'a> {
    pub promoted: bool,
    pub forked_from: Option<&'a str>,
    /// Mint as a RESCUE head (overwrite/rewind/restore/load displaced a
    /// line and this head keeps it). Persisted as `rescue: true` so the GC
    /// retention bound can tell rescue heads from user-named ones; the key
    /// is written ONLY when true, so ordinary heads stay byte-identical.
    pub rescue: bool,
}

/// Options of [`HeadStore::move_head`] — `{reason = "move"}`.
#[derive(Debug, Clone)]
pub struct MoveOptions<'a> {
    pub reason: &'a str,
}

impl Default for MoveOptions<'_> {
    fn default() -> Self {
        MoveOptions { reason: "move" }
    }
}

/// The write side of the head store over the platform-selected rooted
/// authority held by a [`Publisher`]. Timestamps come from the injected
/// clock ([`Self::with_now_epoch_ms`]); production keeps the system clock.
pub struct HeadStore<'a> {
    publisher: &'a Publisher,
    now_epoch_ms: Box<dyn Fn() -> u64 + Send>,
}

impl<'a> HeadStore<'a> {
    /// `new HeadStore({headsDir, tmpDir, currentFile})` collapsed onto one
    /// publisher: the paths come from the store layout, staging rides the
    /// rooted authority's tmp/.
    pub fn new(publisher: &'a Publisher) -> Self {
        HeadStore {
            publisher,
            now_epoch_ms: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or_default()
            }),
        }
    }

    /// Inject the clock (deterministic in
    /// tests).
    pub fn with_now_epoch_ms(mut self, now: impl Fn() -> u64 + Send + 'static) -> Self {
        self.now_epoch_ms = Box::new(now);
        self
    }

    fn now_iso(&self) -> String {
        crate::init::iso_ms_utc((self.now_epoch_ms)() as i64)
    }

    /// `#pathFor`: `heads/<encodeURIComponent(assertHeadName(name))>.json`
    /// as a root-relative publication path. The name gate runs HERE, so
    /// every entry point that resolves a name enforces the name law.
    fn rel_for(&self, name: &str) -> Result<String, CheckpointError> {
        Ok(format!("heads/{}", head_filename(name)?))
    }

    /// Whether planned ASCII head names must be compared without case.
    pub(crate) fn folds_head_case(&self) -> bool {
        let root = self.publisher.rooted();
        root.apfs_name_policy().map_or_else(
            || root.dir_name_semantics("heads").folds_boundaries(),
            |policy| policy.folds_case(),
        )
    }

    /// A head is the file spelled EXACTLY by its name. Where `heads/` may
    /// fold case (case-insensitive APFS, NTFS), opening `heads/MAIN.json`
    /// finds `heads/main.json`: a read would hand head `main` to a caller
    /// that asked for `MAIN`, and a write would replace it. On macOS even
    /// case-sensitive volumes can match normalized names. Where aliasing is
    /// possible, a file found by its name counts only if that
    /// exact spelling is among the directory's entries; otherwise this
    /// refuses `head/name-alias`. The head's contents are not compared with
    /// its filename (STORE-FORMAT V10: that mismatch is never refused), and a
    /// directory that cannot fold is not listed at all.
    fn refuse_alias(&self, name: &str, rel: &str) -> Result<(), CheckpointError> {
        let rooted = self.publisher.rooted();
        if !cfg!(target_os = "macos") && !rooted.dir_name_semantics("heads").folds_boundaries() {
            return Ok(());
        }
        let file = rel.strip_prefix("heads/").unwrap_or(rel);
        let spelled_exactly = rooted
            .read_dir("heads")?
            .is_some_and(|entries| entries.iter().any(|entry| entry.name == file));
        if spelled_exactly {
            return Ok(());
        }
        Err(refusal(
            "head/name-alias",
            format!(
                "head {name} resolves to a file with a different spelling on this filesystem. \
                 Choose a name the filesystem treats as distinct."
            ),
            JsonObject::from([
                ("name", JsonValue::from(name)),
                ("file", JsonValue::from(file)),
            ]),
        ))
    }

    /// Probe a head by READ (never lstat — see the module doc): ENOENT is
    /// the ONE recognized absence, every other error propagates untouched
    pub fn exists(&self, name: &str) -> Result<bool, CheckpointError> {
        let rel = self.rel_for(name)?;
        match self
            .publisher
            .rooted()
            .read_file_bounded(&rel, HEAD_BUDGET)?
        {
            None => Ok(false),
            Some(_) => {
                self.refuse_alias(name, &rel)?;
                Ok(true)
            }
        }
    }

    /// Raw stored head object (a plain parse). Absent →
    /// `head/missing`; non-object → typed `head/bad-shape` (divergence
    /// note in the module doc).
    fn read_raw(&self, name: &str) -> Result<JsonObject, CheckpointError> {
        let rel = self.rel_for(name)?;
        let bytes = match self
            .publisher
            .rooted()
            .read_file_bounded(&rel, HEAD_BUDGET)?
        {
            Some(bytes) => {
                self.refuse_alias(name, &rel)?;
                bytes
            }
            None => {
                return Err(refusal(
                    "head/missing",
                    format!("no head named {name}"),
                    JsonObject::from([("name", JsonValue::from(name))]),
                ));
            }
        };
        let text = String::from_utf8(bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::new(),
            )
        })?;
        match parse_json(&text)?.into_object() {
            Some(object) => Ok(object),
            None => Err(refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::from([
                    ("field", JsonValue::from("$")),
                    ("expected", JsonValue::from("an object")),
                ]),
            )),
        }
    }

    fn write_head(&self, rel: &str, head: &JsonObject) -> Result<(), CheckpointError> {
        let bytes = canonical_bytes(&JsonValue::Object(head.clone()))?;
        crate::record::durable_write_via_tmp_verified(self.publisher, rel, &bytes, HEAD_BUDGET)
    }

    /// Validate a raw head snapshot and return its canonical bytes without
    /// touching disk. Enforces canonical `checkpoint_id`, canonical JSON
    /// encoding, `HEAD_BUDGET` size limit, strict head shape (`decode_head`),
    /// embedded `name` matching `name`, and typed optional rescue/workspace
    /// metadata (`rescue`, `workspace`, `reclaimed_at`). Unknown extra fields
    /// are preserved verbatim.
    fn validate_raw_head(
        name: &str,
        rel: &str,
        raw: &JsonObject,
    ) -> Result<Vec<u8>, CheckpointError> {
        RecordId::from_json_field(raw.get("checkpoint_id"))?;
        let bytes = canonical_bytes(&JsonValue::Object(raw.clone()))?;
        if bytes.len() as u64 > HEAD_BUDGET.bytes {
            return Err(checkpoint_fs::error::budget_exceeded(
                rel,
                HEAD_BUDGET.role,
                bytes.len() as u64,
                HEAD_BUDGET.bytes,
            ));
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::new(),
            )
        })?;
        let decoded = decode_head(text)?;
        if decoded.name != name {
            return Err(refusal(
                "head/bad-shape",
                format!(
                    "head field \"name\" ({:?}) does not match head name {name:?}",
                    decoded.name
                ),
                JsonObject::from([
                    ("field", JsonValue::from("name")),
                    ("expected", JsonValue::from(name)),
                ]),
            ));
        }
        if let Some(rescue) = raw.get("rescue") {
            if !matches!(rescue, JsonValue::Bool(_)) {
                return Err(bad_head_shape("rescue", "a boolean"));
            }
        }
        for field in ["workspace", "reclaimed_at"] {
            if let Some(value) = raw.get(field) {
                if value.as_str().is_none() {
                    return Err(bad_head_shape(field, "a string"));
                }
            }
        }
        Ok(bytes)
    }

    /// Preflight check for [`Self::restore_raw`] without touching disk, so
    /// multi-head replay can refuse any malformed recreated snapshot before
    /// writing any step.
    pub(crate) fn check_restore_raw(
        &self,
        name: &str,
        raw: &JsonObject,
    ) -> Result<(), CheckpointError> {
        let rel = self.rel_for(name)?;
        Self::validate_raw_head(name, &rel, raw)?;
        Ok(())
    }

    /// Restore a raw head object verbatim from a snapshot (used by undo/redo
    /// when recreating a head). Preserves every field — `workspace`,
    /// `reclaimed_at`, `created_at`, `updated_at`, `rescue`, move metadata,
    /// and any unknown extra fields — while enforcing the same name,
    /// existence, alias, unreadable-head, schema, canonical-JSON, and budget
    /// checks as any other head write.
    pub fn restore_raw(&self, name: &str, raw: &JsonObject) -> Result<JsonObject, CheckpointError> {
        let rel = self.rel_for(name)?;
        let bytes = Self::validate_raw_head(name, &rel, raw)?;
        // THE WRITE-PERMISSION ANSWER: proceed only when
        // absence was genuinely observed; any unreadable state or alias propagates.
        if self.exists(name)? {
            return Err(refusal(
                "head/exists",
                format!("head {name} already exists"),
                JsonObject::from([("name", JsonValue::from(name))]),
            ));
        }
        crate::record::durable_write_via_tmp_verified(self.publisher, &rel, &bytes, HEAD_BUDGET)?;
        Ok(raw.clone())
    }

    /// Mint a head at `checkpoint_id`
    /// Refuses `head/bad-name` and
    /// `head/exists`. Both timestamps stamp the same clock reading.
    pub fn create(
        &self,
        name: &str,
        checkpoint_id: &str,
        options: &CreateOptions<'_>,
    ) -> Result<JsonObject, CheckpointError> {
        let rel = self.rel_for(name)?;
        // THE WRITE-PERMISSION ANSWER: proceed only when
        // absence was genuinely observed; any unreadable state propagates.
        if self.exists(name)? {
            return Err(refusal(
                "head/exists",
                format!("head {name} already exists"),
                JsonObject::from([("name", JsonValue::from(name))]),
            ));
        }
        let at = self.now_iso();
        let mut head = JsonObject::from([
            ("name", JsonValue::from(name)),
            ("checkpoint_id", JsonValue::from(checkpoint_id)),
            ("promoted", JsonValue::Bool(options.promoted)),
            (
                "forked_from",
                match options.forked_from {
                    Some(from) => JsonValue::from(from),
                    None => JsonValue::Null,
                },
            ),
            ("created_at", JsonValue::from(at.as_str())),
            ("updated_at", JsonValue::from(at.as_str())),
        ]);
        if options.rescue {
            head.set("rescue", JsonValue::Bool(true));
        }
        self.write_head(&rel, &head)?;
        Ok(head)
    }

    /// Re-point a head — what "overwrite" means, never a record rewrite
    /// adds `previous_checkpoint_id`,
    /// `last_move_reason`, `updated_at`; unknown fields ride along like
    /// the ECMAScript spread.
    pub fn move_head(
        &self,
        name: &str,
        checkpoint_id: &str,
        options: &MoveOptions<'_>,
    ) -> Result<JsonObject, CheckpointError> {
        let rel = self.rel_for(name)?;
        let mut head = self.read_raw(name)?;
        let previous = head
            .get("checkpoint_id")
            .cloned()
            .unwrap_or(JsonValue::Null);
        head.set("checkpoint_id", JsonValue::from(checkpoint_id));
        head.set("previous_checkpoint_id", previous);
        head.set("last_move_reason", JsonValue::from(options.reason));
        head.set("updated_at", JsonValue::from(self.now_iso().as_str()));
        self.write_head(&rel, &head)?;
        Ok(head)
    }

    /// Promotion is a durable pin ON THE HEAD RECORD: stamps `promoted` and
    /// nothing else but `updated_at`.
    pub fn set_promoted(&self, name: &str, promoted: bool) -> Result<JsonObject, CheckpointError> {
        let rel = self.rel_for(name)?;
        let mut head = self.read_raw(name)?;
        head.set("promoted", JsonValue::Bool(promoted));
        head.set("updated_at", JsonValue::from(self.now_iso().as_str()));
        self.write_head(&rel, &head)?;
        Ok(head)
    }

    /// Mark a head as a workspace's save line: stamps a string `workspace`
    /// field (the workspace id) and nothing else but `updated_at`.
    /// Idempotent: a head that already names this workspace is not
    /// rewritten. Refuses `head/workspace-mismatch` for a head that names
    /// another workspace. Workspace heads are ordinary heads to every other
    /// verb (the field rides through moves like any unknown field); only GC
    /// retention reads it.
    pub fn set_workspace(
        &self,
        name: &str,
        workspace_id: &str,
    ) -> Result<JsonObject, CheckpointError> {
        let rel = self.rel_for(name)?;
        let mut head = self.read_raw(name)?;
        match head.get("workspace").and_then(JsonValue::as_str) {
            Some(existing) if existing == workspace_id => return Ok(head),
            Some(other) => return Err(workspace_mismatch(name, other)),
            None => {}
        }
        head.set("workspace", JsonValue::from(workspace_id));
        head.set("updated_at", JsonValue::from(self.now_iso().as_str()));
        self.write_head(&rel, &head)?;
        Ok(head)
    }

    /// Turn a workspace's save line into its rescue: `rescue: true`, the
    /// `workspace` id and `reclaimed_at` (the instant retention starts).
    /// GC then keeps it for the workspace-rescue age and never counts it
    /// against the store-wide rescue bound. Idempotent: an already stamped
    /// head keeps its ORIGINAL `reclaimed_at`, so a resumed reclaim never
    /// extends retention. Refuses `head/workspace-mismatch` for a head that
    /// names another workspace.
    pub fn stamp_workspace_rescue(
        &self,
        name: &str,
        workspace_id: &str,
    ) -> Result<JsonObject, CheckpointError> {
        let rel = self.rel_for(name)?;
        let mut head = self.read_raw(name)?;
        if let Some(other) = head
            .get("workspace")
            .and_then(JsonValue::as_str)
            .filter(|existing| *existing != workspace_id)
        {
            return Err(workspace_mismatch(name, other));
        }
        let had_time = head
            .get("reclaimed_at")
            .and_then(JsonValue::as_str)
            .is_some();
        if head.get("rescue") == Some(&JsonValue::Bool(true))
            && head.get("workspace").and_then(JsonValue::as_str) == Some(workspace_id)
            && had_time
        {
            return Ok(head);
        }
        let at = self.now_iso();
        head.set("rescue", JsonValue::Bool(true));
        head.set("workspace", JsonValue::from(workspace_id));
        if !had_time {
            head.set("reclaimed_at", JsonValue::from(at.as_str()));
        }
        head.set("updated_at", JsonValue::from(at.as_str()));
        self.write_head(&rel, &head)?;
        Ok(head)
    }

    /// The inverse of [`Self::stamp_workspace_rescue`], for a workspace that
    /// is being restored: remove `rescue` and `reclaimed_at`, so retention no
    /// longer ages the head out (an unstamped workspace head is a live save
    /// line, which GC never closes). The head keeps its `workspace` id.
    /// Idempotent; refuses `head/workspace-mismatch` for a head that names
    /// another workspace and changes nothing for a head that names none.
    pub fn unstamp_workspace_rescue(
        &self,
        name: &str,
        workspace_id: &str,
    ) -> Result<JsonObject, CheckpointError> {
        let rel = self.rel_for(name)?;
        let mut head = self.read_raw(name)?;
        match head.get("workspace").and_then(JsonValue::as_str) {
            Some(existing) if existing == workspace_id => {}
            Some(other) => return Err(workspace_mismatch(name, other)),
            None => return Ok(head),
        }
        if head.get("rescue").is_none() && head.get("reclaimed_at").is_none() {
            return Ok(head);
        }
        head.remove("rescue");
        head.remove("reclaimed_at");
        head.set("updated_at", JsonValue::from(self.now_iso().as_str()));
        self.write_head(&rel, &head)?;
        Ok(head)
    }

    /// Delete ONE NAME and nothing else:
    /// plain force-remove of the file after the `head/missing` read-back.
    /// Every checkpoint the head reached stays reachable by id until GC;
    /// the verbs journal around this, never inside it.
    pub fn delete(&self, name: &str) -> Result<JsonObject, CheckpointError> {
        let head = self.read_raw(name)?;
        let root = self.publisher.rooted();
        root.revalidate_binding()?;
        let heads = root.open_child_root("heads")?;
        heads.remove_entry(&head_filename(name)?)?;
        heads.sync_held_directory()?;
        Ok(head)
    }

    /// The current-head name: absent file →
    /// `Ok(None)`; ANY other error propagates rather than ever reading as
    /// "no current head".
    pub fn current(&self) -> Result<Option<String>, CheckpointError> {
        let bytes = match self
            .publisher
            .rooted()
            .read_file_bounded(CURRENT_HEAD_FILE, ByteBudget::CURRENT_HEAD)?
        {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let text = String::from_utf8(bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::new(),
            )
        })?;
        Ok(Some(decode_current_head(&text)?))
    }

    /// Point `current-head.json` at a named head: refuses `head/missing` when
    /// the named head is absent; writes canonical `{name, updated_at}`.
    pub fn set_current(&self, name: &str) -> Result<String, CheckpointError> {
        if !self.exists(name)? {
            return Err(refusal(
                "head/missing",
                format!("no head named {name}"),
                JsonObject::from([("name", JsonValue::from(name))]),
            ));
        }
        let row = JsonObject::from([
            ("name", JsonValue::from(name)),
            ("updated_at", JsonValue::from(self.now_iso().as_str())),
        ]);
        let bytes = canonical_bytes(&JsonValue::Object(row))?;
        crate::record::durable_write_via_tmp_verified(
            self.publisher,
            CURRENT_HEAD_FILE,
            &bytes,
            ByteBudget::CURRENT_HEAD,
        )?;
        Ok(name.to_string())
    }
}
