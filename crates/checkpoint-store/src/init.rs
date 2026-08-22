//! Disposable store initialization — the `openStore` bootstrap
//! (`src/store.mjs:1434-1497`).
//!
//! Bootstrap mirrors the JS in every observable byte:
//!
//! - the four working directories are ensured — `objects/`, `records/`,
//!   `heads/`, `tmp/` (`store.mjs:1321`) — and `quarantine/` deliberately is
//!   NOT (it appears only after an actual quarantine; INTERFACES.md §layout);
//! - a fresh config stamps `integrity = hashCanonical(config − ["integrity"])`
//!   via `writeConfig` (`store.mjs:60-75`) and carries
//!   `settings.env_key_kdf = {algorithm:"scrypt", salt: b64(16 random bytes),
//!   N:32768, r:8, p:1}` (`newKdfSettings`, `store.mjs:69-71`, with
//!   `DEFAULT_SCRYPT = {N: 1<<15, r:8, p:1}`, `envelope.mjs:172`);
//! - `lanes` records the engine registry snapshot (`registry.snapshot()`,
//!   `lanes.mjs:90-98`) — here derived from checkpoint-history's pinned read
//!   model so write side and read side can never disagree;
//! - init is IDEMPOTENT (archaeology ambiguity #1): reopening an existing
//!   valid store re-reads it, refuses nothing for existing, and writes only
//!   what bootstrap actually needs;
//! - `store/kdf-salt-missing` and `store/config-unstamped` fire ONLY when the
//!   store already has ≥ 1 record (`store.mjs:1489-1520`) — on an empty store
//!   the missing salt/integrity is repaired instead;
//! - absent store.json is the recognized absence; unreadable/tampered/
//!   foreign configs propagate their own typed refusals from
//!   [`checkpoint_format::config`] exactly as `loadConfig` raises them.
//!
//! # Gate-2 wave-1 hardening: pinned parent authority
//!
//! The bootstrap previously began with a raw
//! `std::fs::create_dir_all(store_root)` BEFORE any authority was acquired.
//! An attacker controlling the parent directory could redirect the entire
//! store by planting a symlink at the final path component. The acquisition
//! now runs entirely through rooted handles:
//!
//! 1. the store root's PARENT directory is opened as a [`StdRootedDir`] and
//!    its identity witnessed (`FS-THREAT-MODEL §4` — the one ambient
//!    resolution);
//! 2. after the [`InitAuthorityProbe`] seam hook, the parent NAME is
//!    re-witnessed against the pinned identity (read-only ambient lstat) —
//!    a parent swapped in that window is the typed refusal
//!    `store/parent-swapped`, before ANY effect;
//! 3. the final component is validated WITHOUT following symlinks through
//!    the pinned handle (lstat): a symlinked store root — dangling or not —
//!    is the typed refusal `store/root-symlink`; a non-directory is
//!    `fs/type-mismatch`;
//! 4. a missing store root is created THROUGH the parent handle
//!    (`create_dir`, no-follow reopen on race), then opened as a child-root
//!    authority (`open_child_root`);
//! 5. the publisher's own root open must witness the SAME identity as the
//!    child-root authority (`fs/root-identity-changed` otherwise), closing
//!    the check-to-use window between creation and publication;
//! 6. ALL layout creation (`objects/ records/ heads/ tmp/`) happens through
//!    the publisher's pinned store-root handle, as before.
//!
//! Parity notes (documented divergences, both pre-existing):
//! - MISSING ANCESTOR directories of the parent are still created with a
//!   recursive ambient ensure exactly as the JS `ensureDir` chain did — the
//!   hardening boundary is the FINAL component (the store root itself),
//!   which is never created or resolved through an ambient path;
//! - the config write flows through `Publisher::durable_write_via_tmp`
//!   (tmp/-staged, crash-orphan confinement to `tmp/` preserved); its
//!   cross-directory promote rename remains publish.rs's documented
//!   divergence, owned by the publish lane.
//!
//! # Gate-3 divergence (documented)
//!
//! JS bootstrap takes the per-project FILE lock and waits out contention,
//! re-reading under the lock (`store.mjs:1420-1432, 1477-1480`). File locking
//! is Gate-3 scope. This port keeps the same RE-READ-UNDER-GUARD discipline
//! against a process-wide mutex: concurrent inits inside ONE process are
//! serialized and the loser re-reads the winner's bytes; cross-process
//! contention is NOT guarded until Gate 3 lands the real lock. Classification:
//! safety-correction deferred by conductor ruling — disposable single-writer
//! stores only.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use checkpoint_format::config::{
    assert_store_ownership, decode_config, stamp_config, StoreConfig, STORE_FILE,
    STORE_SCHEMA_VERSION,
};
use checkpoint_format::layout::StorePaths;
use checkpoint_format::records::SCHEMA_VERSION;
use checkpoint_format::{canonical_bytes, canonicalize, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind, StdRootedDir};
use checkpoint_history::lanes::LaneRegistryReader;

use crate::publish::Publisher;
use crate::rand::{base64, random_bytes};
use crate::record::flatten;

/// `DEFAULT_SCRYPT.N` (`envelope.mjs:172`: `{N: 1 << 15, r: 8, p: 1}`).
pub const DEFAULT_SCRYPT_N: i64 = 32_768;

/// The process-wide stand-in for the JS file lock (see module docs).
static STORE_WRITE_GUARD: Mutex<()> = Mutex::new(());

/// Serialize mutating verbs within this process until Gate 3 brings the real
/// file lock. Poisoned-guard recovery matches "the lock protects ordering,
/// not memory": a panicked holder leaves no broken invariant behind.
pub(crate) fn writer_guard() -> MutexGuard<'static, ()> {
    STORE_WRITE_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A freshly opened (or reopened) store.
pub struct InitializedStore {
    publisher: Publisher,
    config: StoreConfig,
}

impl InitializedStore {
    /// The stamped config as stored (integrity included).
    pub fn config(&self) -> &StoreConfig {
        &self.config
    }

    pub fn project_id(&self) -> Option<&str> {
        self.config.project_id()
    }

    pub fn root_id(&self) -> Option<&str> {
        self.config.root_id()
    }

    pub fn paths(&self) -> &StorePaths {
        self.publisher.paths()
    }

    /// The write authority over this store's layout (for callers composing
    /// further publications around an initialized store).
    pub fn publisher(&self) -> &Publisher {
        &self.publisher
    }
}

/// What one `init_store` call did: the open store plus whether THIS call
/// wrote (created or repaired) the config. Receipts are lightweight data
/// (GATE2-INTERFACES.md §Plans and receipts posture).
pub struct InitOutcome {
    pub store: InitializedStore,
    /// True when THIS call wrote `store.json` (fresh creation or repair).
    pub created: bool,
}

/// Test seam for the authority-acquisition window, mirroring
/// checkpoint-capture's `RaceProbe` convention: the hook fires at the one
/// point a racing attacker could act between pinning the parent authority
/// and any validation or mutation of the store-root component. Production
/// passes `()`.
pub trait InitAuthorityProbe {
    /// Called after the parent directory's handle is pinned and its identity
    /// witnessed, BEFORE the parent name is re-witnessed and the store-root
    /// component is validated/created.
    fn on_parent_pinned(&self, _parent: &Path) {}
}

impl InitAuthorityProbe for () {}

/// Open (or create) the disposable store at `root`
/// (`openStore`, `src/store.mjs:1303+`). `now_epoch_ms` is the injected
/// clock, consulted once for a fresh `created_at`.
///
/// Idempotent: reopening an existing valid store returns its stored config
/// unchanged (`created == false`), never a `store/exists` refusal.
pub fn init_store(
    root: &Path,
    project_id: &str,
    root_id: &str,
    now_epoch_ms: impl Fn() -> u64,
) -> Result<InitOutcome, CheckpointError> {
    init_store_with_probe(root, project_id, root_id, now_epoch_ms, &())
}

/// [`init_store`] with an authority-race probe injected (test seam; see
/// [`InitAuthorityProbe`]). The public contract is identical.
pub fn init_store_with_probe(
    root: &Path,
    project_id: &str,
    root_id: &str,
    now_epoch_ms: impl Fn() -> u64,
    probe: &impl InitAuthorityProbe,
) -> Result<InitOutcome, CheckpointError> {
    // PINNED PARENT AUTHORITY FIRST (wave-1 hardening): no ambient mutation
    // happens before a rooted handle pins the parent of the store root.
    let store_rooted = acquire_store_root(root, probe)?;
    let publisher = Publisher::open(root)?;
    // Close the check-to-use window between creating/opening the store root
    // through the parent authority and the publisher's own root open (§4):
    // a name swapped in between must not redirect publication.
    if publisher.rooted().identity() != store_rooted.identity() {
        return Err(root_identity_changed(root));
    }
    drop(store_rooted);
    let paths = publisher.paths().clone();

    // The four working directories; quarantine/ deliberately NOT created
    // (store.mjs:1321 — it appears only after an actual quarantine).
    {
        let rooted = publisher.rooted();
        for dir in ["objects", "records", "heads", "tmp"] {
            rooted.ensure_dir_all(dir)?;
        }
    }

    let root_str = root.display().to_string();
    let load = |publisher: &Publisher| -> Result<Option<JsonObject>, CheckpointError> {
        let bytes = match publisher
            .rooted()
            .read_file_bounded(STORE_FILE, ByteBudget::STORE_CONFIG)?
        {
            None => return Ok(None),
            Some(bytes) => bytes,
        };
        // Node's readFile(path, "utf8") lossy-decodes; the format crate's
        // parser refuses invalid UTF-8 instead (pinned divergence).
        let text = String::from_utf8(bytes).map_err(|_| json_invalid_utf8())?;
        let config = decode_config(&text, &root_str)?;
        assert_store_ownership(&config, project_id, root_id, &root_str)?;
        Ok(Some(config.value().clone()))
    };

    let mut current = load(&publisher)?;
    let mut created = false;
    if needs_bootstrap(current.as_ref()) {
        // BOOTSTRAP IS A WRITE, SO IT TAKES THE LOCK LIKE EVERY OTHER WRITE
        // (store.mjs:1475). In-process guard; see module docs for the
        // Gate-3 divergence.
        let _guard = writer_guard();
        // RE-READ UNDER THE GUARD. Whoever held it before us may have just
        // created this store, and THEIR config is the authoritative one
        // (store.mjs:1477-1480, MUTANT:bootstrap-stale-read).
        current = load(&publisher)?;
        if needs_bootstrap(current.as_ref()) {
            let has_records = {
                let reader =
                    checkpoint_history::records::RecordStoreReader::new(&paths.records_dir);
                !reader.list_ids().map_err(flatten)?.is_empty()
            };
            match current.take() {
                None => {
                    current = Some(write_config(
                        &publisher,
                        &fresh_config(project_id, root_id, now_epoch_ms())?,
                    )?);
                    created = true;
                }
                Some(mut config) => {
                    // A missing KDF salt is only safe to mint on a store that
                    // has never written a checkpoint (store.mjs:1484-1496).
                    let salt_missing = !config
                        .get("settings")
                        .and_then(JsonValue::as_object)
                        .is_some_and(|settings| settings.contains_key("env_key_kdf"));
                    if salt_missing {
                        if has_records {
                            return Err(kdf_salt_missing(&root_str));
                        }
                        let mut settings = config
                            .get("settings")
                            .and_then(JsonValue::as_object)
                            .cloned()
                            .unwrap_or_default();
                        settings.set("env_key_kdf", JsonValue::Object(new_kdf_settings()?));
                        config.set("settings", JsonValue::Object(settings));
                        config = write_config(&publisher, &config)?;
                        created = true;
                    }
                    // Bring a pre-integrity store under the hash — but ONLY if
                    // it has no records yet (store.mjs:1500-1519).
                    if !matches!(config.get("integrity"), Some(JsonValue::Str(_))) {
                        if has_records {
                            return Err(config_unstamped(&root_str));
                        }
                        config = write_config(&publisher, &config)?;
                        created = true;
                    }
                    current = Some(config);
                }
            }
        }
    }

    let config_value = current.expect("needs_bootstrap false implies a config exists");
    // Hand back the validated view of the final bytes (also proves the stamp
    // we just wrote decodes clean).
    let text = canonicalize(&JsonValue::Object(config_value))?;
    let config = decode_config(&text, &root_str)?;
    Ok(InitOutcome {
        store: InitializedStore { publisher, config },
        created,
    })
}

/// Acquire authority over the store root through its PINNED PARENT (see the
/// module docs, "pinned parent authority"). Returns the child-root authority
/// on the store root itself; the caller cross-checks it against whatever the
/// publisher opens.
fn acquire_store_root(
    root: &Path,
    probe: &impl InitAuthorityProbe,
) -> Result<StdRootedDir, CheckpointError> {
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| path_invalid_root(root))?;
    let parent_path = match root.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."), // a bare relative store name sits in cwd
    };

    let parent = match StdRootedDir::open(&parent_path) {
        Ok(parent) => parent,
        // Parity with the JS recursive ensureDir (`store.mjs:1321`): missing
        // ANCESTORS are still ensured ambiently exactly as before this
        // hardening. The FINAL component — the store root itself — is never
        // created or resolved through an ambient path; everything below acts
        // through the pinned handle.
        Err(e) if e.code == "ENOENT" => {
            std::fs::create_dir_all(&parent_path).map_err(|e| {
                checkpoint_fs::error::io(
                    e,
                    "ensure store-root parents",
                    &parent_path.display().to_string(),
                )
            })?;
            StdRootedDir::open(&parent_path)?
        }
        Err(e) => return Err(e),
    };
    let pinned_identity = parent.identity();

    // The acquisition window: a racing attacker swaps directories HERE.
    probe.on_parent_pinned(&parent_path);

    // Re-witness the NAME against the pinned identity (read-only ambient
    // lstat) BEFORE any effect. A swapped parent refuses typed instead of
    // creating anything through the redirected path.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = std::fs::symlink_metadata(&parent_path).map_err(|e| {
            checkpoint_fs::error::io(
                e,
                "re-witness store-root parent",
                &parent_path.display().to_string(),
            )
        })?;
        if (now.dev(), now.ino()) != (pinned_identity.device, pinned_identity.inode) {
            return Err(parent_swapped(root, &parent_path));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pinned_identity;
    }

    // Validate/resolve the final component WITHOUT following symlinks (C3):
    // lstat through the pinned handle answers what the NAME currently is.
    match parent.metadata(name)? {
        Some(meta) => match meta.kind {
            EntryKind::Dir => {}
            // Dangling or not — a symlinked store root is refused, never
            // followed: an attacker controlling the parent must not be able
            // to redirect the store onto a directory of their choosing.
            EntryKind::Symlink => return Err(store_root_symlink(root)),
            other => {
                return Err(checkpoint_fs::error::type_mismatch(
                    name,
                    "directory",
                    other.describe(),
                ))
            }
        },
        None => parent.ensure_dir_all(name)?,
    }

    // Open the created/existing store root as a rooted authority THROUGH the
    // parent handle: no-follow on the name (a symlink swapped into the race
    // window fails typed `fs/type-mismatch`, never followed), identity
    // witnessed exactly like any authority acquisition (R2).
    parent.open_child_root(name)
}

/// `needsBootstrap(found)` (`store.mjs:1401`): no config, no KDF salt block,
/// or a non-string `integrity` all require bootstrap work.
fn needs_bootstrap(config: Option<&JsonObject>) -> bool {
    match config {
        None => true,
        Some(config) => {
            !config
                .get("settings")
                .and_then(JsonValue::as_object)
                .is_some_and(|settings| settings.contains_key("env_key_kdf"))
                || !matches!(config.get("integrity"), Some(JsonValue::Str(_)))
        }
    }
}

/// `writeConfig` (`store.mjs:61-74`): stamp, serialize canonically, durableWrite.
fn write_config(publisher: &Publisher, config: &JsonObject) -> Result<JsonObject, CheckpointError> {
    let stamped = stamp_config(config)?;
    let bytes = canonical_bytes(&JsonValue::Object(stamped.clone()))?;
    publisher.durable_write_via_tmp(STORE_FILE, &bytes)?;
    Ok(stamped)
}

/// The fresh-config draft (`store.mjs:1482-1488`) plus the registry snapshot
/// the constructor passes as `lanes` (the CLI registers files/env/state,
/// `bin/checkpoint.mjs:213`; the read model lives in checkpoint-history).
fn fresh_config(
    project_id: &str,
    root_id: &str,
    now_epoch_ms: u64,
) -> Result<JsonObject, CheckpointError> {
    Ok(JsonObject::from([
        ("schema_version", JsonValue::from(STORE_SCHEMA_VERSION)),
        ("record_schema_version", JsonValue::from(SCHEMA_VERSION)),
        ("project_id", JsonValue::from(project_id)),
        ("root_id", JsonValue::from(root_id)),
        (
            "created_at",
            JsonValue::from(iso_ms_utc(now_epoch_ms as i64)),
        ),
        (
            "settings",
            JsonValue::Object(JsonObject::from([(
                "env_key_kdf",
                JsonValue::Object(new_kdf_settings()?),
            )])),
        ),
        ("lanes", registry_snapshot()),
    ]))
}

/// `newKdfSettings` (`store.mjs:69-71`) over `DEFAULT_SCRYPT`
/// (`envelope.mjs:172`): scrypt with a fresh public 16-byte salt.
///
/// The salt is OS entropy via [`crate::rand`] — getrandom exclusively, no
/// deterministic fallback (wave-1 hardening: the old fallback was ALWAYS
/// used on Windows, making salts predictable). An unavailable entropy source
/// refuses typed `random/entropy-unavailable`; a store is never bootstrapped
/// over a predictable salt.
pub fn new_kdf_settings() -> Result<JsonObject, CheckpointError> {
    let salt = random_bytes(16)?;
    Ok(JsonObject::from([
        ("algorithm", JsonValue::from("scrypt")),
        ("salt", JsonValue::from(base64(&salt))),
        ("N", JsonValue::Int(DEFAULT_SCRYPT_N)),
        ("r", JsonValue::Int(8)),
        ("p", JsonValue::Int(1)),
    ]))
}

/// `registry.snapshot()` (`lanes.mjs:90-98`): names default-sorted, each lane
/// as `{name, codec_version, capabilities}` — no codecs, just the contract.
/// Derived from checkpoint-history's pinned engine lanes so the write-side
/// snapshot cannot drift from the read-side model.
fn registry_snapshot() -> JsonValue {
    let registry = LaneRegistryReader::engine_lanes();
    JsonValue::Array(
        registry
            .names()
            .into_iter()
            .map(|name| {
                let lane = registry
                    .get(name)
                    .expect("name comes from the same registry");
                JsonValue::Object(JsonObject::from([
                    ("name", JsonValue::from(lane.name)),
                    ("codec_version", JsonValue::Int(lane.codec_version)),
                    (
                        "capabilities",
                        JsonValue::Object(JsonObject::from([
                            ("restorable", JsonValue::Bool(lane.capabilities.restorable)),
                            (
                                "report_only",
                                JsonValue::Bool(lane.capabilities.report_only),
                            ),
                            (
                                "scopes",
                                JsonValue::Array(
                                    lane.capabilities
                                        .scopes
                                        .iter()
                                        .map(|scope| JsonValue::from(scope.as_str()))
                                        .collect(),
                                ),
                            ),
                        ])),
                    ),
                ]))
            })
            .collect(),
    )
}

/// The store root's final path component is a symlink (dangling or not):
/// refused, never followed — an attacker controlling the parent directory
/// must not be able to redirect the store onto a directory of their
/// choosing. ADDITIVE Rust-only code (wave-1 hardening; the JS engine never
/// defended its own bootstrap).
fn store_root_symlink(root: &Path) -> CheckpointError {
    checkpoint_format::error::refusal(
        "store/root-symlink",
        format!(
            "refusing to open store root {}: the final path component is a symlink and the \
             parent directory is not trusted to resolve it",
            root.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root.display().to_string())),
            (
                "recover",
                JsonValue::from(
                    "create the store at a real directory path; remove the symlink at the \
                     store-root name",
                ),
            ),
        ]),
    )
}

/// The parent directory's NAME stopped resolving to the identity pinned at
/// authority acquisition (renamed/replaced in the check-to-use window).
/// Refused before ANY effect, so nothing is ever written through the
/// redirected path. ADDITIVE Rust-only code (wave-1 hardening).
fn parent_swapped(root: &Path, parent: &Path) -> CheckpointError {
    checkpoint_format::error::refusal(
        "store/parent-swapped",
        format!(
            "the parent {} of store root {} was replaced after its authority was pinned; \
             refusing to create or open the store through a redirected path",
            parent.display(),
            root.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root.display().to_string())),
            ("parent", JsonValue::from(parent.display().to_string())),
            (
                "recover",
                JsonValue::from("retry the init on a stable parent directory"),
            ),
        ]),
    )
}

/// The publisher's root open witnessed a different identity than the
/// child-root authority acquired through the pinned parent: the store-root
/// name was swapped in between. Reuses the fs vocabulary of `RootedDir`'s
/// revalidation arm.
fn root_identity_changed(root: &Path) -> CheckpointError {
    checkpoint_format::error::refusal(
        "fs/root-identity-changed",
        format!(
            "store root {} changed identity between authority acquisition and publisher open",
            root.display()
        ),
        JsonObject::from([("root", JsonValue::from(root.display().to_string()))]),
    )
}

/// The path cannot yield a store-root component at all (`/`, `.`, `..`,
/// non-UTF-8 tails): there is nothing to pin a name onto.
fn path_invalid_root(root: &Path) -> CheckpointError {
    checkpoint_fs::error::path_invalid(
        &root.display().to_string(),
        "the store root needs a final path component that names the store directory",
    )
}

fn kdf_salt_missing(root: &str) -> CheckpointError {
    let store_file = Path::new(root).join(STORE_FILE);
    checkpoint_format::error::refusal(
        "store/kdf-salt-missing",
        format!(
            "store config at {} has lost settings.env_key_kdf; minting a new salt would make \
             every passphrase-sealed value permanently unopenable",
            store_file.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root)),
            (
                "recover",
                JsonValue::from(
                    "restore the original store.json (the salt is not secret, but it is not regenerable)",
                ),
            ),
        ]),
    )
}

fn config_unstamped(root: &str) -> CheckpointError {
    let store_file = Path::new(root).join(STORE_FILE);
    checkpoint_format::error::refusal(
        "store/config-unstamped",
        format!(
            "store config at {} carries no integrity hash but the store has history; refusing \
             rather than stamping whatever it now says",
            store_file.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root)),
            (
                "recover",
                JsonValue::from(
                    "restore the original store.json, or stamp it deliberately with a tool that knows what it is vouching for",
                ),
            ),
        ]),
    )
}

fn json_invalid_utf8() -> CheckpointError {
    checkpoint_format::error::refusal(
        "json/invalid-utf8",
        "input is not valid UTF-8",
        JsonObject::new(),
    )
}

/// JS `new Date(epoch_ms).toISOString()` — always UTC, always four-digit
/// year (for the years this engine will ever write), exactly three fraction
/// digits and a `Z`. Zero dependencies: Howard Hinnant's civil-from-days.
pub fn iso_ms_utc(epoch_ms: i64) -> String {
    let days = epoch_ms.div_euclid(86_400_000);
    let ms_of_day = epoch_ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let second_of_day = ms_of_day / 1000;
    let millis = ms_of_day % 1000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60
    )
}

/// Days since 1970-01-01 → (year, month, day) in the proleptic Gregorian
/// calendar (Hinnant 2017; exact for negative days too).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097); // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{MintArgs, RecordWriter};
    use checkpoint_format::{hash_canonical, omit};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-store-init-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            TempRoot(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn store_json_bytes(&self) -> Vec<u8> {
            std::fs::read(self.0.join(STORE_FILE)).unwrap()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const FIXED_MS: u64 = 1_787_000_000_000; // 2026-08-17T20:53:20.000Z

    fn init_at(root: &Path) -> InitOutcome {
        init_store(root, "proj", "root", || FIXED_MS).unwrap()
    }

    /// Double init is idempotent AND byte-stable: the second open rewrites
    /// nothing, so both reads see identical store.json bytes.
    #[test]
    fn double_init_returns_the_same_config_bytes() {
        let root = TempRoot::new("double");
        let first = init_at(root.path());
        assert!(first.created);
        let after_first = root.store_json_bytes();

        let second = init_at(root.path());
        assert!(!second.created);
        assert_eq!(root.store_json_bytes(), after_first);
        assert_eq!(second.store.project_id(), Some("proj"));
        assert_eq!(second.store.root_id(), Some("root"));
    }

    /// Persisted-bytes claim: the config on disk is the canonical form of the
    /// pinned field set, stamped with integrity over config − ["integrity"],
    /// independently recomputed here.
    #[test]
    fn fresh_config_is_canonical_integrity_stamped_and_lane_shaped() {
        let root = TempRoot::new("bytes");
        init_at(root.path());
        let text = String::from_utf8(root.store_json_bytes()).unwrap();
        let parsed = checkpoint_format::parse_json(&text).unwrap();
        let object = parsed.as_object().unwrap();

        // Field set and pinned values.
        assert_eq!(object.get("schema_version"), Some(&JsonValue::from("1.0")));
        assert_eq!(
            object.get("record_schema_version"),
            Some(&JsonValue::from("1.0"))
        );
        assert_eq!(object.get("project_id"), Some(&JsonValue::from("proj")));
        assert_eq!(object.get("root_id"), Some(&JsonValue::from("root")));
        assert_eq!(
            object.get("created_at"),
            Some(&JsonValue::from(iso_ms_utc(FIXED_MS as i64)))
        );
        let kdf = object
            .get("settings")
            .and_then(JsonValue::as_object)
            .unwrap()
            .get("env_key_kdf")
            .and_then(JsonValue::as_object)
            .unwrap();
        assert_eq!(kdf.get("algorithm"), Some(&JsonValue::from("scrypt")));
        assert_eq!(kdf.get("N"), Some(&JsonValue::Int(DEFAULT_SCRYPT_N)));
        assert_eq!(kdf.get("r"), Some(&JsonValue::Int(8)));
        assert_eq!(kdf.get("p"), Some(&JsonValue::Int(1)));
        // b64(16 random bytes) is exactly 24 chars ending "==".
        let salt = kdf.get("salt").and_then(JsonValue::as_str).unwrap();
        assert_eq!(salt.len(), 24);
        assert!(salt.ends_with("=="));

        // lanes = the engine registry snapshot: env/files/state sorted, v1.
        let lanes = object.get("lanes").and_then(JsonValue::as_array).unwrap();
        let names: Vec<&str> = lanes
            .iter()
            .filter_map(|lane| lane.as_object())
            .filter_map(|lane| lane.get("name"))
            .filter_map(JsonValue::as_str)
            .collect();
        assert_eq!(names, ["env", "files", "state"]);
        let state = lanes
            .iter()
            .find(|lane| lane.as_object().unwrap().get("name") == Some(&JsonValue::from("state")))
            .and_then(JsonValue::as_object)
            .unwrap();
        assert_eq!(state.get("codec_version"), Some(&JsonValue::Int(1)));
        let caps = state
            .get("capabilities")
            .and_then(JsonValue::as_object)
            .unwrap();
        assert_eq!(caps.get("restorable"), Some(&JsonValue::Bool(false)));
        assert_eq!(caps.get("report_only"), Some(&JsonValue::Bool(true)));
        assert_eq!(caps.get("scopes"), Some(&JsonValue::Array(Vec::new())));

        // Integrity independently recomputed over config − ["integrity"].
        let claimed = object.get("integrity").and_then(JsonValue::as_str).unwrap();
        let actual = hash_canonical(&JsonValue::Object(omit(object, &["integrity"]))).unwrap();
        assert_eq!(claimed, actual);

        // And the whole file is the canonical rendering (no extra whitespace,
        // keys sorted) — parse-and-re-serialize must be a fixed point.
        assert_eq!(canonicalize(&parsed).unwrap(), text);
    }

    /// Layout law: objects/, records/, heads/, tmp/ exist; quarantine/ does
    /// not (it appears only after an actual quarantine).
    #[test]
    fn init_creates_four_dirs_and_not_quarantine() {
        let root = TempRoot::new("layout");
        init_at(root.path());
        for dir in ["objects", "records", "heads", "tmp"] {
            assert!(root.path().join(dir).is_dir(), "{dir} must exist");
        }
        assert!(
            !root.path().join("quarantine").exists(),
            "quarantine must not exist on a fresh store"
        );
    }

    /// Reopening a FOREIGN store (different project/root ids) refuses, like
    /// loadConfig's ownership arm.
    #[test]
    fn foreign_store_refuses_on_reopen() {
        let root = TempRoot::new("foreign");
        init_at(root.path());
        let Err(err) = init_store(root.path(), "other", "root", || FIXED_MS) else {
            panic!("foreign store must refuse");
        };
        assert_eq!(err.code, "store/foreign-store");
    }

    /// Seeded helper: rewrite store.json WITHOUT env_key_kdf but with a valid
    /// stamp — the "salt lost" shape the salt-refusal guards against.
    fn drop_salt(root: &Path) {
        let text = String::from_utf8(std::fs::read(root.join(STORE_FILE)).unwrap()).unwrap();
        let mut object = checkpoint_format::parse_json(&text)
            .unwrap()
            .into_object()
            .unwrap();
        let mut settings = object
            .get("settings")
            .and_then(JsonValue::as_object)
            .cloned()
            .unwrap();
        settings.remove("env_key_kdf");
        object.set("settings", JsonValue::Object(settings));
        let stamped = stamp_config(&object).unwrap();
        std::fs::write(
            root.join(STORE_FILE),
            canonical_bytes(&JsonValue::Object(stamped)).unwrap(),
        )
        .unwrap();
    }

    /// Seed one record through the crate's own mint.
    fn seed_record(root: &Path) {
        let publisher = Publisher::open(root).unwrap();
        let writer = RecordWriter::new(&publisher);
        writer
            .mint(&MintArgs::new("proj", "root", "seed-ts"))
            .unwrap();
    }

    /// On an EMPTY store, a lost salt is repaired silently…
    #[test]
    fn lost_salt_repairs_when_no_records_exist() {
        let root = TempRoot::new("salt-repair");
        init_at(root.path());
        drop_salt(root.path());
        let outcome = init_at(root.path());
        assert!(outcome.created, "repair writes a new config");
        let text = String::from_utf8(root.store_json_bytes()).unwrap();
        let object = checkpoint_format::parse_json(&text)
            .unwrap()
            .into_object()
            .unwrap();
        assert!(object
            .get("settings")
            .and_then(JsonValue::as_object)
            .is_some_and(|s| s.contains_key("env_key_kdf")));
    }

    /// …but on a store WITH history, minting a new salt would make every
    /// sealed value permanently unopenable — refuse loudly (store.mjs:1489).
    #[test]
    fn lost_salt_refuses_once_records_exist() {
        let root = TempRoot::new("salt-refusal");
        init_at(root.path());
        seed_record(root.path());
        drop_salt(root.path());
        let Err(err) = init_store(root.path(), "proj", "root", || FIXED_MS) else {
            panic!("lost salt with history must refuse");
        };
        assert_eq!(err.code, "store/kdf-salt-missing");
        assert!(err.message.contains("permanently unopenable"));
        assert!(err.detail.contains_key("recover"));
    }

    /// On a store WITH history the unstamped config refuses rather than
    /// laundering whatever an editor changed (store.mjs:1500-1519).
    #[test]
    fn unstamped_config_refuses_only_with_records() {
        let root = TempRoot::new("unstamped-empty");
        init_at(root.path());
        // Drop the integrity FIELD entirely (decode tolerates absence).
        let text = String::from_utf8(root.store_json_bytes()).unwrap();
        let mut object = checkpoint_format::parse_json(&text)
            .unwrap()
            .into_object()
            .unwrap();
        object.remove("integrity");
        std::fs::write(
            root.path().join(STORE_FILE),
            canonical_bytes(&JsonValue::Object(object)).unwrap(),
        )
        .unwrap();

        // Empty store: re-stamped honestly.
        let outcome = init_at(root.path());
        assert!(outcome.created);

        // Now with history: refuse.
        let root = TempRoot::new("unstamped-history");
        init_at(root.path());
        seed_record(root.path());
        let text = String::from_utf8(root.store_json_bytes()).unwrap();
        let mut object = checkpoint_format::parse_json(&text)
            .unwrap()
            .into_object()
            .unwrap();
        object.remove("integrity");
        std::fs::write(
            root.path().join(STORE_FILE),
            canonical_bytes(&JsonValue::Object(object)).unwrap(),
        )
        .unwrap();
        let Err(err) = init_store(root.path(), "proj", "root", || FIXED_MS) else {
            panic!("unstamped config with history must refuse");
        };
        assert_eq!(err.code, "store/config-unstamped");
        assert!(err.message.contains("has history"));
        assert!(err.detail.contains_key("recover"));
    }
}
