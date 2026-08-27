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
#[path = "init/tests.rs"]
mod tests;
