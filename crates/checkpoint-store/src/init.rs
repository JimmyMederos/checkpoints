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
//! 0. the requested store-root path is FIRST lexically normalized into an
//!    absolute path ([`normalize_absolute_lexical`]): relative inputs are
//!    absolutized against the working directory; `.` and redundant
//!    separators are dropped; `..` pops one real component (clamping at
//!    the filesystem root / Windows prefix root). The normalization is
//!    deliberately LEXICAL, never symlink-resolving — links on the path
//!    are refused by the walk below, not followed, so resolving them here
//!    would silently do the attacker's redirection first. Without this,
//!    the component filter below silently DROPPED `..`, mis-placing
//!    `../store` at `./store`;
//! 1. MISSING ANCESTOR directories of the parent are NO LONGER created by
//!    an ambient recursive ensure (second adversarial round): the parent
//!    path is walked from the FILESYSTEM ROOT SIDE with read-only lstats
//!    down to the deepest existing directory anchor — an existing
//!    non-directory refuses typed `fs/type-mismatch`, an existing SYMLINK
//!    refuses typed `store/parent-symlink` (never followed, dangling or
//!    not) — and every missing component is then created THROUGH the held
//!    handle one level at a time, each child re-opened as the next
//!    no-follow, identity-witnessed authority before descending;
//! 2. the store root's PARENT directory is opened as a [`PlatformRootedDir`] and
//!    its identity witnessed (`FS-THREAT-MODEL §4` — the one ambient
//!    resolution);
//! 3. after the [`InitAuthorityProbe`] seam hook, the parent NAME is
//!    re-witnessed against the pinned identity (read-only ambient lstat) —
//!    a parent swapped in that window is the typed refusal
//!    `store/parent-swapped`, before ANY effect. Because the pinned
//!    identity is the DEEPEST chain component resolved through the created
//!    handle chain, this witness covers swaps at ANY ancestor position: a
//!    renamed-and-replaced intermediate changes what the parent path
//!    resolves to;
//! 4. the final component is validated WITHOUT following symlinks through
//!    the pinned handle (lstat): a symlinked store root — dangling or not —
//!    is the typed refusal `store/root-symlink`; a non-directory is
//!    `fs/type-mismatch`;
//! 5. a missing store root is created THROUGH the parent handle
//!    (`create_dir`, no-follow reopen on race), then opened as a child-root
//!    authority (`open_child_root`);
//! 6. the publisher's own root open must witness the SAME identity as the
//!    child-root authority (`fs/root-identity-changed` otherwise), closing
//!    the check-to-use window between creation and publication;
//! 7. ALL layout creation (`objects/ records/ heads/ tmp/`) happens through
//!    the publisher's pinned store-root handle, as before.
//!
//! Parity note (documented divergence, superseded): the JS `ensureDir`
//! chain created missing ancestors with an ambient recursive ensure; that
//! ambient mutation is deliberately NOT preserved — it let an attacker
//! control every byte of the birth environment of arbitrary directories.
//! The store-root FINAL component itself was already never created or
//! resolved through an ambient path.
//!
//! The config write flows through `durable_write_via_tmp_verified`
//! semantics (tmp/-staged, crash-orphan confinement to `tmp/` preserved)
//! WITH a post-promote content expectation (`store-config` role) so the
//! bootstrap receipt certifies the promoted bytes; its cross-directory
//! promote rename remains publish.rs's documented divergence, owned by the
//! publish lane.
//!
//! # Gate-3 locking (real cross-platform lock)
//!
//! JS bootstrap takes the per-project FILE lock and waits out contention,
//! re-reading under the lock (`store.mjs:1420-1432, 1477-1480`). The
//! in-process `writer_guard` stand-in is RETIRED: bootstrap now wraps its
//! write in the real [`crate::lock`] protocol (`lock.json` link claim), and
//! the JS deadline semantics are preserved verbatim — a bounded wait (5 s),
//! retry ONLY on `lock/held`, a 25 ms backoff, and a config RE-READ between
//! attempts so the loser adopts the winner's bytes rather than minting a
//! second identity. The pre-lock-read window keeps its NAME through the
//! `open-store:pre-lock-read` pause point ([`crate::lock::pause_point`]).

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_format::config::{
    assert_store_ownership, decode_config, stamp_config, StoreConfig, STORE_FILE,
    STORE_SCHEMA_VERSION,
};
use checkpoint_format::layout::StorePaths;
use checkpoint_format::records::SCHEMA_VERSION;
use checkpoint_format::{canonical_bytes, canonicalize, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir};
use checkpoint_history::lanes::LaneRegistryReader;

use crate::publish::Publisher;
use crate::rand::{base64, random_bytes};
use crate::record::flatten;

/// `DEFAULT_SCRYPT.N` (`envelope.mjs:172`: `{N: 1 << 15, r: 8, p: 1}`).
pub const DEFAULT_SCRYPT_N: i64 = 32_768;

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
    let normalized = normalize_absolute_lexical(root)?;
    let store_rooted = acquire_store_root(&normalized, probe)?;
    // The publisher opens the NORMALIZED path: a raw traversal form
    // ("a/../store") would fail its ambient open on components the
    // normalization legitimately erased. The identity cross-check below
    // still proves both opens saw the same directory.
    let publisher = Publisher::open(&normalized)?;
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

    // THE PRE-LOCK READ IS DONE. Everything that can go wrong with bootstrap
    // goes wrong in the window that opens here, so the window has a NAME
    // (`store.mjs:1408`, ported in crate::lock::pause_point; seam name
    // reported to the conductor for registration).
    crate::lock::pause_point("open-store:pre-lock-read");

    if needs_bootstrap(current.as_ref()) {
        // THE LOSER WAITS FOR THE WINNER RATHER THAN FAILING
        // (store.mjs:1410-1440): bounded deadline, retry ONLY lock/held,
        // 25 ms backoff, config re-read between attempts.
        let deadline =
            Instant::now() + Duration::from_millis(crate::lock::DEFAULT_BOOTSTRAP_WAIT_MS);
        while needs_bootstrap(current.as_ref()) {
            // BOOTSTRAP IS A WRITE, SO IT TAKES THE LOCK LIKE EVERY OTHER
            // WRITE (store.mjs:1475) — the real cross-platform lock now.
            let outcome = crate::lock::with_lock(&paths.root, "open-store", |_lock| {
                // RE-READ UNDER THE LOCK. Whoever held it before us may have
                // just created this store, and THEIR config is the
                // authoritative one (store.mjs:1477-1480,
                // MUTANT:bootstrap-stale-read).
                let mut current = load(&publisher)?;
                let mut wrote = false;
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
                            wrote = true;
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
                                wrote = true;
                            }
                            // Bring a pre-integrity store under the hash — but ONLY if
                            // it has no records yet (store.mjs:1500-1519).
                            if !matches!(config.get("integrity"), Some(JsonValue::Str(_))) {
                                if has_records {
                                    return Err(config_unstamped(&root_str));
                                }
                                config = write_config(&publisher, &config)?;
                                wrote = true;
                            }
                            current = Some(config);
                        }
                    }
                }
                Ok((current, wrote))
            });
            match outcome {
                Ok((config, wrote)) => {
                    current = config;
                    created |= wrote;
                    break;
                }
                Err(err) => {
                    // HANDLER: rethrows — only lock/held inside the deadline is
                    // retried; every other error, and a timeout, propagates the
                    // real lock failure (store.mjs:1425-1432).
                    if err.code != "lock/held" || Instant::now() >= deadline {
                        return Err(err);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                    current = load(&publisher)?;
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

/// Lexically normalize a requested store path into a NORMALIZED ABSOLUTE
/// path, before any authority acquisition (wave-1 hardening REV 3 blocker
/// correction).
///
/// Algorithm:
///
/// 1. a RELATIVE input is first absolutized against
///    [`std::env::current_dir`] (`cwd.join(path)` — an absolute or
///    prefixed replacement input replaces the cwd wholesale);
/// 2. the components of that absolute path are then rebuilt left to right:
///    [`Component::Prefix`] (Windows drive/UNC/verbatim shapes) and
///    [`Component::RootDir`] are preserved VERBATIM; [`Component::CurDir`]
///    is skipped; repeated separators collapse naturally because
///    `components()` never yields them as separate entries;
/// 3. [`Component::ParentDir`] pops the last pushed NORMAL component via
///    [`PathBuf::pop`]. Popping past the root keeps the root: POSIX says
///    `/.. == /`, and on Windows `pop` stops at the prefix+root
///    (`C:\.. == C:\`) and at the bare prefix (`C:`), never below.
///
/// WHY LEXICAL, NOT SYMLINK-RESOLVING normalization: symlinks on the store
/// path are REFUSED by the anchor walk ([`acquire_parent_authority`] and the
/// final-component check), never followed. A canonicalize() pass would
/// RESOLVE those links first — doing the attacker's redirection for them,
/// and turning the typed `store/parent-symlink` refusal into silent
/// following. Lexical normalization only removes `.`/`..`/redundant
/// separators from what the user actually asked for; every remaining
/// component is still walked, lstat'ed, and refused if it is a link.
pub(crate) fn normalize_absolute_lexical(path: &Path) -> Result<PathBuf, CheckpointError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let cwd = std::env::current_dir().map_err(|e| {
            checkpoint_fs::error::io(
                e,
                "resolve the current directory",
                &path.display().to_string(),
            )
        })?;
        // A prefix-carrying input ("C:foo" drive-relative on Windows)
        // replaces the cwd here by push() semantics; such inputs stay
        // drive-relative lexically (documented unportable edge).
        cwd.join(path)
    };

    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // Clamps at the root: pop() is a no-op returning false on
                // "/", "C:\", and bare prefixes — never pops below them.
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Ok(normalized)
}

/// Acquire authority over the store root through its PINNED PARENT (see the
/// module docs, "pinned parent authority"). Returns the child-root authority
/// on the store root itself; the caller cross-checks it against whatever the
/// publisher opens.
fn acquire_store_root(
    root: &Path,
    probe: &impl InitAuthorityProbe,
) -> Result<PlatformRootedDir, CheckpointError> {
    // BLOCKER CORRECTION (REV 3): normalize the requested store-root path
    // into a normalized ABSOLUTE LEXICAL path BEFORE anything derives from
    // it. Without this, `../store` lost its ParentDir component in the
    // anchor walk and the store silently landed at `./store`; `a/../b`
    // collapsed to `a/b`. Everything below (name, parent, probe path,
    // re-witness, anchor walk) consumes the normalized form; user-facing
    // refusals keep echoing the ORIGINAL `root`.
    let normalized = normalize_absolute_lexical(root)?;
    let name = normalized
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| path_invalid_root(root))?;
    let parent_path = match normalized.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."), // a bare relative store name sits in cwd
    };

    let parent = acquire_parent_authority(&parent_path)?;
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

/// Acquire authority over the store-root PARENT without any AMBIENT MUTATION
/// (wave-1 hardening, second adversarial round — replaces the old ENOENT →
/// `create_dir_all` fallback that gave an attacker-controlled path ambient
/// birth over arbitrary directories):
///
/// 1. the component list is walked from the FILESYSTEM ROOT SIDE with
///    read-only lstats (through each pinned handle, never following a
///    terminal symlink) down to the deepest existing directory anchor. An
///    existing non-directory refuses typed `fs/type-mismatch`; an existing
///    SYMLINK refuses typed `store/parent-symlink` — never followed,
///    dangling or not, mirroring `store/root-symlink` one level up;
/// 2. every MISSING component is created THROUGH the currently held handle
///    (`ensure_dir_all` on a single validated component: create through the
///    pinned parent, no-follow reopen that type-checks whatever won any
///    creation race) and the child is re-opened as the next authority
///    ([`PlatformRootedDir::open_child_root`]: no-follow on the name, identity
///    witnessed) before descending — so a symlink swapped in at ANY missing
///    position between check and create fails typed instead of being
///    followed;
/// 3. the resulting DIRECT-parent authority is returned. The caller's
///    post-pin re-witness (ambient lstat of the parent NAME against the
///    pinned identity) then covers swaps at ANY ancestor position, because
///    the pinned identity is the deepest chain component resolved THROUGH
///    this handle chain: a renamed-and-replaced intermediate changes what
///    the parent path resolves to.
///
/// INPUT INVARIANT (REV 3): `parent_path` arrives already normalized by
/// [`normalize_absolute_lexical`] — absolute, no CurDir, no ParentDir, no
/// redundant separators. The Normal-only filter below therefore drops
/// NOTHING meaningful; it survives only as defense in depth for the
/// non-UTF-8 refusal.
fn acquire_parent_authority(parent_path: &Path) -> Result<PlatformRootedDir, CheckpointError> {
    let mut components: Vec<String> = Vec::new();
    for component in parent_path.components() {
        if let std::path::Component::Normal(part) = component {
            components.push(
                part.to_str()
                    .ok_or_else(|| path_invalid_component(parent_path))?
                    .to_string(),
            );
        }
    }
    if components.is_empty() {
        // The parent IS its own anchor (the filesystem root itself, `.`, or
        // a drive root): nothing above it can be created or misdirected.
        return PlatformRootedDir::open(parent_path);
    }

    // Anchor at the filesystem-root side: the root prefix for absolute
    // paths, the working directory for relative ones.
    let anchor_path: PathBuf = if parent_path.is_absolute() {
        parent_path.ancestors().last().unwrap().to_path_buf()
    } else {
        PathBuf::from(".")
    };
    let mut authority = PlatformRootedDir::open(&anchor_path)?;
    for component in &components {
        match authority.metadata(component)? {
            Some(meta) => match meta.kind {
                EntryKind::Dir => {}
                EntryKind::Symlink => return Err(store_parent_symlink(parent_path)),
                other => {
                    return Err(checkpoint_fs::error::type_mismatch(
                        component,
                        "directory",
                        other.describe(),
                    ))
                }
            },
            None => {
                // Create ONE level, through the held handle — never an
                // ambient recursive ensure. The reopen inside type-checks
                // whatever won a creation race.
                authority.ensure_dir_all(component)?;
            }
        }
        authority = authority.open_child_root(component)?;
    }
    Ok(authority)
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
///
/// The durable write carries the store-config role's content expectation
/// (`sha256(bytes)` computed BEFORE staging), so a bootstrap/repair receipt
/// certifies the PROMOTED bytes at `store.json`, not merely a staged inode.
fn write_config(publisher: &Publisher, config: &JsonObject) -> Result<JsonObject, CheckpointError> {
    let stamped = stamp_config(config)?;
    let bytes = canonical_bytes(&JsonValue::Object(stamped.clone()))?;
    crate::record::durable_write_via_tmp_verified(
        publisher,
        STORE_FILE,
        &bytes,
        ByteBudget::STORE_CONFIG,
    )?;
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
/// redirected path. ADDITIVE Rust-only code (wave-1 hardening). Unix-only
/// by construction: the dev/ino re-witness it answers is acquired in the
/// `cfg(unix)` arm of `acquire_store_root`; other platforms have no pinned
/// identity to compare against yet.
#[cfg(unix)]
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

/// A component ON THE PARENT PATH (not the store-root name itself) is a
/// symlink — dangling or not: refused, never followed. An attacker able to
/// plant a link anywhere above the store root must not be able to redirect
/// where the store (or its freshly created ancestors) come to life.
/// ADDITIVE Rust-only code (wave-1 hardening, second adversarial round).
fn store_parent_symlink(root: &Path) -> CheckpointError {
    checkpoint_format::error::refusal(
        "store/parent-symlink",
        format!(
            "refusing to open store root {}: a component on the parent path is a symlink and \
             the path above the store root is not trusted to resolve it",
            root.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root.display().to_string())),
            (
                "recover",
                JsonValue::from(
                    "create the store under real directories; remove the symlink on the \
                     parent path",
                ),
            ),
        ]),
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

/// An ANCESTOR component of the store path is not usable as a directory
/// name at all (non-UTF-8): there is nothing to pin or create through.
fn path_invalid_component(path: &Path) -> CheckpointError {
    checkpoint_fs::error::path_invalid(
        &path.display().to_string(),
        "the store path contains a component that is not valid UTF-8",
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
    use checkpoint_fs::{ContentExpectation, PublishOptions};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    // (was re-exported through the retired writer_guard's imports)
    use std::sync::Mutex;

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

    // -----------------------------------------------------------------------
    // Wave-1 second adversarial round: ancestor acquisition + receipts.
    // -----------------------------------------------------------------------

    /// Deep nonexistent ancestor chains are still created — but THROUGH the
    /// handle chain, one level at a time: every component on the parent path
    /// is a REAL directory afterwards (never a link), and the store
    /// bootstraps idempotently as before.
    #[test]
    fn deep_missing_ancestor_chain_is_created_through_handles() {
        let base = TempRoot::new("deep-chain");
        let store_root = base.path().join("a/b/c/store");

        let outcome = init_store(&store_root, "proj", "root", || FIXED_MS).unwrap();
        assert!(outcome.created);

        for prefix in ["a", "a/b", "a/b/c", "a/b/c/store"] {
            let path = base.path().join(prefix);
            let meta = std::fs::symlink_metadata(&path).expect(prefix);
            assert!(
                meta.is_dir(),
                "{prefix} must be a real directory (not a symlink)"
            );
        }
        for dir in ["objects", "records", "heads", "tmp"] {
            assert!(store_root.join(dir).is_dir(), "{dir} must exist");
        }

        // Idempotent reopen over the freshly built chain.
        let again = init_store(&store_root, "proj", "root", || FIXED_MS).unwrap();
        assert!(!again.created);
    }

    /// A symlink planted at ANY missing-component position of the parent
    /// chain refuses typed (`store/parent-symlink`) and nothing is created
    /// past it: the link target stays untouched, no sibling is born.
    #[cfg(unix)]
    #[test]
    fn symlink_at_any_missing_ancestor_position_refuses_typed() {
        use std::os::unix::fs::symlink;

        const CHAIN: [&str; 3] = ["a", "b", "c"];
        for position in 0..CHAIN.len() {
            let base = TempRoot::new("sym-pos");
            std::fs::create_dir_all(base.path()).unwrap();

            // Real directories up to (not including) `position`.
            let mut seeded = base.path().to_path_buf();
            for component in &CHAIN[..position] {
                seeded = seeded.join(component);
                std::fs::create_dir_all(&seeded).unwrap();
            }
            // The hostile link at the missing position, pointing OUTSIDE.
            let outside = base.path().join("outside");
            std::fs::create_dir(&outside).unwrap();
            std::fs::write(outside.join("sentinel"), b"untouched").unwrap();
            symlink(&outside, seeded.join(CHAIN[position])).unwrap();

            let store_root = base.path().join("a/b/c/store");
            let Err(err) = init_store(&store_root, "proj", "root", || FIXED_MS) else {
                panic!("position {position}: symlinked ancestor must refuse");
            };
            assert_eq!(err.code, "store/parent-symlink", "{err} (at {position})");

            // The link target was never followed or populated.
            assert_eq!(
                std::fs::read(outside.join("sentinel")).unwrap(),
                b"untouched"
            );
            assert_eq!(
                std::fs::read_dir(&outside).unwrap().count(),
                1,
                "nothing may be created through the link"
            );
            // Nothing appeared beyond the linked name either.
            let around = base
                .path()
                .join(CHAIN[..position].iter().collect::<PathBuf>());
            if position > 0 {
                assert_eq!(
                    std::fs::read_dir(around).unwrap().count(),
                    1,
                    "no sibling beyond the symlink at position {position}"
                );
            }
            assert!(!store_root.exists());
        }
    }

    /// An EXISTING non-directory on the parent path refuses with the fs
    /// type vocabulary — it is never clobbered or bypassed.
    #[test]
    fn non_directory_existing_ancestor_refuses_type_mismatch() {
        let base = TempRoot::new("file-ancestor");
        std::fs::create_dir_all(base.path()).unwrap();
        std::fs::write(base.path().join("a"), b"i am not a directory").unwrap();

        let Err(err) = init_store(&base.path().join("a/b/store"), "proj", "root", || FIXED_MS)
        else {
            panic!("non-directory ancestor must refuse");
        };
        assert_eq!(err.code, "fs/type-mismatch", "{err}");
        assert_eq!(
            std::fs::read(base.path().join("a")).unwrap(),
            b"i am not a directory"
        );
    }

    /// An INTERMEDIATE ancestor swapped between creation steps (here:
    /// deterministically at the established post-pin seam, the one window
    /// acquisition cannot itself observe) refuses typed: the pinned
    /// identity is the deepest chain component resolved THROUGH the created
    /// handles, so renaming an intermediate away and planting a decoy chain
    /// changes what the parent path resolves to. Nothing is written through
    /// either path.
    // Windows-target builds compile this unix-only race fixture but never
    // run it (acquisition proof is cfg(unix)) — dead-code expected (review F6).
    #[cfg_attr(windows, allow(dead_code))]
    struct SwapAncestorRace {
        base: PathBuf,
    }

    impl InitAuthorityProbe for SwapAncestorRace {
        fn on_parent_pinned(&self, _parent: &Path) {
            let intermediate = self.base.join("a/b");
            std::fs::rename(&intermediate, self.base.join("b-away")).expect("swap rename");
            std::fs::create_dir_all(intermediate.join("c")).expect("plant decoy chain");
        }
    }

    #[cfg(unix)]
    #[test]
    fn intermediate_ancestor_swapped_between_steps_refuses_and_writes_nothing() {
        let base = TempRoot::new("anc-swap");
        let probe = SwapAncestorRace {
            base: base.path().to_path_buf(),
        };

        let Err(err) = init_store_with_probe(
            &base.path().join("a/b/c/store"),
            "proj",
            "root",
            || FIXED_MS,
            &probe,
        ) else {
            panic!("swapped intermediate ancestor must refuse");
        };
        assert_eq!(err.code, "store/parent-swapped", "{err}");

        // The decoy chain holds NOTHING: no layout leaked into it.
        assert!(
            std::fs::read_dir(base.path().join("a/b/c"))
                .unwrap()
                .next()
                .is_none(),
            "decoy chain must stay empty"
        );
        // The renamed-away tree holds nothing either.
        assert!(
            std::fs::read_dir(base.path().join("b-away/c"))
                .unwrap()
                .next()
                .is_none(),
            "renamed-away chain must stay empty"
        );
    }

    /// BLOCKER-1 COMPLETENESS (store.json): with the exact option shape
    /// `write_config` now carries (`expected_content` under the
    /// `store-config` role), a final-name swap between the promotion rename
    /// and the verification refuses typed — the bootstrap never earns a
    /// receipt for attacker bytes at `store.json`.
    #[test]
    fn store_json_final_name_swapped_between_rename_and_verification_refuses() {
        use checkpoint_format::sha256_hex;
        use std::sync::Mutex;

        let base = TempRoot::new("config-swap");
        let store = base.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let publisher = Publisher::open(&store).unwrap();

        let bytes = br#"{"staged":"config-bytes"}"#;
        let expected_sha256 = sha256_hex(bytes);
        let final_path = store.join(STORE_FILE);

        let swap = Mutex::new(Some(final_path.clone()));
        let on_boundary = move |name: &str| {
            if name == "save:promoted" {
                let path = swap.lock().unwrap().take().expect("fired twice");
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, b"attacker bytes").unwrap();
            }
        };
        let options = PublishOptions {
            fsync: true,
            on_boundary: Some(&on_boundary),
            on_pre_promote: None,
            expected_content: Some(ContentExpectation {
                sha256_hex: &expected_sha256,
                budget: ByteBudget::STORE_CONFIG,
            }),
        };

        let err = publisher
            .rooted()
            .stage_named_publication("tmp", "write-probe.tmp", bytes, options)
            .unwrap()
            .promote("", STORE_FILE, options)
            .unwrap_err();
        assert_eq!(err.code, "fs/promote-unverified", "{err}");
        match err.detail.get("reason") {
            Some(JsonValue::Str(reason)) => {
                assert!(
                    matches!(reason.as_str(), "identity" | "content"),
                    "{reason}"
                );
            }
            other => panic!("no machine-readable reason in {err}: {other:?}"),
        }
        assert_eq!(std::fs::read(&final_path).unwrap(), b"attacker bytes");
    }

    // -----------------------------------------------------------------------
    // REV 3 blocker correction: lexical normalization of the store path.
    // -----------------------------------------------------------------------

    /// Serializes tests that change the PROCESS working directory —
    /// `std::env::set_current_dir` is process-global, and the rest of the
    /// suite runs on parallel threads (all using absolute temp paths, so
    /// they are indifferent to cwd as long as it is restored).
    static CWD_LOCK: Mutex<()> = Mutex::new(());

    /// Scoped cwd switch: restores the previous directory on drop (so the
    /// `TempRoot` cleanup can remove the tree we chdir'd into).
    struct ChDir(PathBuf);

    impl ChDir {
        fn new(path: &Path) -> Self {
            let old = std::env::current_dir().expect("read cwd");
            std::env::set_current_dir(path).expect("chdir");
            ChDir(old)
        }
    }

    impl Drop for ChDir {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.0).expect("restore cwd");
        }
    }

    /// The pure normalization function, for the shape tables below.
    fn norm(path: &str) -> PathBuf {
        normalize_absolute_lexical(Path::new(path)).unwrap()
    }

    /// A store layout landed EXACTLY at the expected absolute location:
    /// four working dirs plus a stamped store.json.
    fn assert_store_at(dir: &Path) {
        assert!(dir.is_dir(), "{} must be a directory", dir.display());
        assert!(
            dir.join(STORE_FILE).is_file(),
            "config at {}",
            dir.display()
        );
        for sub in ["objects", "records", "heads", "tmp"] {
            assert!(dir.join(sub).is_dir(), "{sub} under {}", dir.display());
        }
    }

    /// "../store" from a cwd-relative position: the store must land at the
    /// LEXICALLY NORMALIZED absolute location (`<base>/store`), and no
    /// decoy sibling may be created inside the cwd itself.
    #[test]
    fn cwd_relative_parent_traversal_lands_at_normalized_location() {
        let _cwd = CWD_LOCK.lock().unwrap();
        let base = TempRoot::new("dotdot-cwd");
        std::fs::create_dir_all(base.path()).unwrap();
        let deep = base.path().join("deep");
        std::fs::create_dir(&deep).unwrap();

        let _guard = ChDir::new(&deep);
        let outcome = init_store(Path::new("../store"), "proj", "root", || FIXED_MS).unwrap();
        drop(_guard);
        assert!(outcome.created);

        assert_store_at(&base.path().join("store"));
        // No decoy: nothing named "store" inside the cwd.
        assert!(
            !deep.join("store").exists(),
            "the old bug placed the store INSIDE the traversal origin"
        );
    }

    /// "a/../store": the ParentDir component pops the pushed "a" instead of
    /// being silently dropped — normalized to `<base>/store`, and NOTHING
    /// is created at `<base>/a`.
    #[test]
    fn inner_dotdot_component_pops_the_pushed_normal() {
        let _cwd = CWD_LOCK.lock().unwrap();
        let base = TempRoot::new("dotdot-inner");
        std::fs::create_dir_all(base.path()).unwrap();

        let _guard = ChDir::new(base.path());
        let outcome = init_store(Path::new("a/../store"), "proj", "root", || FIXED_MS).unwrap();
        drop(_guard);
        assert!(outcome.created);

        assert_store_at(&base.path().join("store"));
        assert!(
            !base.path().join("a").exists(),
            "no intermediate 'a' may be born just to be traversed out of"
        );
    }

    /// "./store", ".//store", and repeated/trailing separators all collapse
    /// to the same plain placement.
    #[test]
    fn curdir_and_redundant_separators_collapse() {
        let _cwd = CWD_LOCK.lock().unwrap();
        for (tag, requested) in [
            ("dot", "./store"),
            ("dotslashslash", ".//store"),
            ("multi-sep", "a//b///c/store"),
        ] {
            let base = TempRoot::new(tag);
            std::fs::create_dir_all(base.path()).unwrap();

            let _guard = ChDir::new(base.path());
            let outcome = init_store(Path::new(requested), "proj", "root", || FIXED_MS).unwrap();
            drop(_guard);
            assert!(outcome.created, "{requested}");

            let expected = match tag {
                "multi-sep" => base.path().join("a/b/c/store"),
                _ => base.path().join("store"),
            };
            assert_store_at(&expected);
        }
    }

    /// ".."-chains reaching past the filesystem root clamp AT THE ROOT
    /// without error ("/.. == /"), per POSIX; Windows prefix roots behave
    /// identically via pop()'s no-op-at-root semantics.
    #[test]
    fn dotdot_chain_clamps_at_filesystem_root() {
        assert_eq!(norm("/.."), PathBuf::from("/"));
        assert_eq!(norm("/../.."), PathBuf::from("/"));
        assert_eq!(norm("/a/b/c/../../../.."), PathBuf::from("/"));
        // And one step short still lands one level deep.
        assert_eq!(norm("/a/b/c/../.."), PathBuf::from("/a"));
    }

    /// End-to-end: a long-but-not-root-clamping ".."-chain from a deep cwd
    /// lands exactly where the arithmetic says, creating only the real
    /// chain components through the handle walk.
    #[test]
    fn long_dotdot_chain_from_deep_cwd_lands_exactly() {
        let _cwd = CWD_LOCK.lock().unwrap();
        let base = TempRoot::new("dotdot-long");
        let deep = base.path().join("a/b/c/d");
        std::fs::create_dir_all(&deep).unwrap();

        // d → c → b → a, then "store".
        let _guard = ChDir::new(&deep);
        let outcome =
            init_store(Path::new("../../../../store"), "proj", "root", || FIXED_MS).unwrap();
        drop(_guard);
        assert!(outcome.created);
        assert_store_at(&base.path().join("store"));
        for prefix in ["a/b/c/d", "a"] {
            assert!(base.path().join(prefix).is_dir(), "{prefix} must remain");
        }
        // Nothing extra appeared anywhere along the walked chain: exactly
        // the traversed 'a' chain plus the store itself.
        let mut names: Vec<String> = std::fs::read_dir(base.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["a", "store"]);
    }

    /// A symlink sitting IN THE NORMALIZED parent chain refuses typed
    /// (`store/parent-symlink`) and its target stays untouched.
    #[cfg(unix)]
    #[test]
    fn symlink_in_normalized_parent_chain_refuses_typed() {
        use std::os::unix::fs::symlink;

        let base = TempRoot::new("sym-norm-chain");
        let parent = base.path().join("real");
        std::fs::create_dir_all(&parent).unwrap();
        let outside = base.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join(".sentinel"), b"untouched").unwrap();
        symlink(&outside, parent.join("link")).unwrap();

        let Err(err) = init_store(&parent.join("link/store"), "proj", "root", || FIXED_MS) else {
            panic!("symlink in the parent chain must refuse");
        };
        assert_eq!(err.code, "store/parent-symlink", "{err}");
        // The link target was never followed or populated.
        assert_eq!(
            std::fs::read(outside.join(".sentinel")).unwrap(),
            b"untouched"
        );
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
        assert!(!parent.join("link/store.json").exists());
    }

    /// WHY LEXICAL IS CORRECT HERE: an UNNORMALIZED input whose `..`
    /// cancels a symlinked component ("link/../store") normalizes the
    /// link AWAY without ever resolving it — the store lands at
    /// `<base>/store` and the link target stays untouched. Resolving
    /// symlinks during normalization would have followed the link AND
    /// defeated the typed refusal that protects every remaining link.
    #[cfg(unix)]
    #[test]
    fn lexical_normalization_never_resolves_cancelled_symlinks() {
        use std::os::unix::fs::symlink;

        let _cwd = CWD_LOCK.lock().unwrap();
        let base = TempRoot::new("sym-cancelled");
        std::fs::create_dir_all(base.path()).unwrap();
        let target = base.path().join("target");
        std::fs::create_dir(&target).unwrap();
        symlink(&target, base.path().join("link")).unwrap();
        std::fs::write(target.join(".sentinel"), b"untouched").unwrap();

        let _guard = ChDir::new(base.path());
        let outcome = init_store(Path::new("link/../store"), "proj", "root", || FIXED_MS).unwrap();
        drop(_guard);
        assert!(outcome.created);
        assert_store_at(&base.path().join("store"));
        // The link's target saw NO traffic through the cancellation.
        assert_eq!(
            std::fs::read(target.join(".sentinel")).unwrap(),
            b"untouched"
        );
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
    }

    /// Pure-function table, PORTABLE rows (POSIX shapes; asserted here on
    /// Linux and anywhere with Unix path semantics).
    #[cfg(unix)]
    #[test]
    fn normalization_shape_table_portable_rows() {
        assert_eq!(norm("/a/b/../c"), PathBuf::from("/a/c"));
        assert_eq!(norm("/a/../.."), PathBuf::from("/"));
        assert_eq!(norm("/."), PathBuf::from("/"));
        assert_eq!(norm("/a/."), PathBuf::from("/a"));
        assert_eq!(norm("/a//b///c"), PathBuf::from("/a/b/c"));
        assert_eq!(norm("//a//b"), PathBuf::from("/a/b")); // POSIX leaves "//" special; Rust components do not
        assert_eq!(norm("/a/b/./../c/./d"), PathBuf::from("/a/c/d"));

        // Relative rows depend on the cwd — pinned under the lock, and
        // compared against the OBSERVED cwd (current_dir is canonical, so
        // this stays honest even when $TMPDIR contains a symlink).
        let _cwd = CWD_LOCK.lock().unwrap();
        let base = TempRoot::new("norm-table");
        std::fs::create_dir_all(base.path()).unwrap();
        let guard = ChDir::new(base.path());
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(norm("a/../b"), cwd.join("b"));
        assert_eq!(norm("."), cwd);
        assert_eq!(norm(".."), cwd.parent().unwrap());
        assert_eq!(norm("a/./b//c/"), cwd.join("a/b/c"));
        drop(guard);
    }

    /// Pure-function table, UNPORTABLE-ON-LINUX rows (Windows prefix
    /// shapes): DOCUMENTED here, ASSERTED only under cfg(windows).
    ///
    /// | input                          | expected output              |
    /// |--------------------------------|------------------------------|
    /// | `C:\a\..\b`                    | `C:\b`                       |
    /// | `C:\..`                        | `C:\` (clamps at drive root) |
    /// | `C:\`                          | `C:\`                        |
    /// | `\\?\C:\a\..\`                 | `\\?\C:\`                    |
    /// | `\\?\UNC\srv\share\a\..\b`     | `\\?\UNC\srv\share\b`        |
    /// | `C:a\..\b`                     | `C:b` (drive-relative kept)  |
    #[cfg(windows)]
    #[test]
    fn normalization_shape_table_windows_prefix_rows() {
        assert_eq!(norm(r"C:\a\..\b"), PathBuf::from(r"C:\b"));
        assert_eq!(norm(r"C:\.."), PathBuf::from(r"C:\"));
        assert_eq!(norm(r"C:\"), PathBuf::from(r"C:\"));
        assert_eq!(norm(r"\\?\C:\a\..\"), PathBuf::from(r"\\?\C:\"));
        assert_eq!(
            norm(r"\\?\UNC\srv\share\a\..\b"),
            PathBuf::from(r"\\?\UNC\srv\share\b")
        );
        assert_eq!(
            norm(r"\\?\UNC\srv\share\.."),
            PathBuf::from(r"\\?\UNC\srv\share\")
        );
    }

    /// Relative WINDOWS inputs with a drive prefix are an honestly
    /// unportable edge: push() semantics replace the process cwd, so such
    /// inputs stay DRIVE-relative lexically. Documented, not asserted off
    /// Windows.
    #[cfg(windows)]
    #[test]
    fn windows_drive_relative_inputs_stay_drive_relative() {
        assert_eq!(norm(r"C:a\..\b"), PathBuf::from(r"C:b"));
    }
}
