//! Disposable store initialization — the bootstrap.
//!
//! Bootstrap, in every observable byte:
//!
//! - the four working directories are ensured — `objects/`, `records/`,
//!   `heads/`, `tmp/` — and `quarantine/` deliberately is
//!   NOT (it appears only after an actual quarantine);
//! - a fresh config stamps `integrity = hashCanonical(config − ["integrity"])`
//!   and carries
//!   `settings.env_key_kdf = {algorithm:"scrypt", salt: b64(16 random bytes),
//!   N:32768, r:8, p:1}`;
//! - `lanes` records the engine registry snapshot — here derived from
//!   checkpoint-history's pinned read
//!   model so write side and read side can never disagree;
//! - init is IDEMPOTENT: reopening an existing
//!   valid store re-reads it, refuses nothing for existing, and writes only
//!   what bootstrap actually needs;
//! - `store/kdf-salt-missing` and `store/config-unstamped` fire ONLY when the
//!   store already has ≥ 1 record — on an empty store
//!   the missing salt/integrity is repaired instead;
//! - absent store.json is the recognized absence; unreadable/tampered/
//!   foreign configs propagate their own typed refusals from
//!   [`checkpoint_format::config`].
//!
//! # Pinned parent authority
//!
//! The bootstrap must not begin with an ambient
//! `std::fs::create_dir_all(store_root)` before any authority is acquired:
//! an attacker controlling the parent directory could redirect the entire
//! store by planting a symlink at the final path component. The acquisition
//! therefore runs entirely through rooted handles:
//!
//! 0. the requested store-root path is FIRST lexically normalized into an
//!    absolute path (`normalize_absolute_lexical`): relative inputs are
//!    absolutized against the working directory; `.` and redundant
//!    separators are dropped; `..` pops one real component (clamping at
//!    the filesystem root / Windows prefix root). The normalization is
//!    deliberately LEXICAL, never symlink-resolving — links on the path
//!    are refused by the walk below, not followed, so resolving them here
//!    would silently do the attacker's redirection first. Without this,
//!    a component filter would silently DROP `..`, mis-placing
//!    `../store` at `./store`;
//! 1. MISSING ANCESTOR directories of the parent are NOT created by
//!    an ambient recursive ensure: the parent
//!    path is walked from the FILESYSTEM ROOT SIDE with read-only lstats
//!    down to the deepest existing directory anchor — an existing
//!    non-directory refuses typed `fs/type-mismatch`, an existing SYMLINK
//!    refuses typed `store/parent-symlink` (never followed, dangling or
//!    not) — and every missing component is then created THROUGH the held
//!    handle one level at a time, each child re-opened as the next
//!    no-follow, identity-witnessed authority before descending. Init
//!    syncs every parent before publishing, including parents of entries
//!    already visible from a failed attempt. On macOS it first identifies
//!    the volume of the store root or the directory where creation begins;
//! 2. the store root's PARENT directory is opened as a `PlatformRootedDir` and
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
//!    the publisher's pinned store-root handle, which is then synced before
//!    config publication or a successful reopen.
//!
//! The bootstrap does not create missing ancestors with an ambient
//! recursive ensure: that ambient mutation would let an attacker
//! control every byte of the birth environment of arbitrary directories.
//! The store-root FINAL component itself is never created or
//! resolved through an ambient path.
//!
//! The config write flows through `durable_write_via_tmp_verified`
//! semantics (tmp/-staged, crash-orphan confinement to `tmp/` preserved)
//! WITH a post-promote content expectation (`store-config` role) so the
//! bootstrap receipt certifies the promoted bytes; its cross-directory
//! promote rename remains publish.rs's documented design.
//!
//! # Locking (real cross-platform lock)
//!
//! Bootstrap takes the per-project FILE lock and waits out contention,
//! re-reading under the lock. It
//! writes under the real [`crate::lock`] protocol (`lock.json` link claim),
//! with a bounded wait (5 s),
//! retry ONLY on `lock/held`, a 25 ms backoff, and a config RE-READ between
//! attempts so the loser adopts the winner's bytes rather than minting a
//! second identity. The pre-lock-read window keeps its NAME through the
//! `open-store:pre-lock-read` pause point ([`crate::lock::pause_point`]).
//! When init adopts a config it did not write, it repeats the path and
//! store-root barriers after reading and validating the visible config.

use std::path::Path;
use std::time::{Duration, Instant};

use checkpoint_format::config::{assert_store_ownership, decode_config, StoreConfig, STORE_FILE};
use checkpoint_format::layout::StorePaths;
use checkpoint_format::{canonicalize, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::ByteBudget;

use crate::publish::Publisher;
use crate::record::flatten;

mod authority;
mod config;
mod errors;
use authority::acquire_store_root;
pub(crate) use authority::normalize_absolute_lexical;
#[cfg(target_os = "macos")]
pub(crate) use authority::open_or_create_writable_store_root;
#[cfg(target_os = "macos")]
pub use authority::require_apfs_store;
pub use config::new_kdf_settings;
use config::{fresh_config, needs_bootstrap, write_config};
use errors::{config_unstamped, json_invalid_utf8, kdf_salt_missing, root_identity_changed};

/// The default scrypt cost: `{N: 1 << 15, r: 8, p: 1}`.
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

    #[cfg(all(test, target_os = "macos"))]
    fn filesystem_type(&self, root: &checkpoint_fs::PlatformRootedDir) -> std::io::Result<String> {
        root.filesystem_type()
    }

    #[cfg(test)]
    fn on_layout_synced(&self) {}
}

impl InitAuthorityProbe for () {}

/// Open (or create) the disposable store at `root`
/// `now_epoch_ms` is the injected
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

/// [`init_store`] for a LEGACY (schema 1.x, loose-object only) store: the
/// same bootstrap, then `schema_version` rewritten to `"1.0"`. Exists so the
/// loose-only write path (the engine writes 1.x stores exactly as before and
/// never puts a pack in one) stays testable and reproducible; new stores are
/// 2.x. An existing store is returned unchanged.
pub fn init_store_legacy_loose(
    root: &Path,
    project_id: &str,
    root_id: &str,
    now_epoch_ms: impl Fn() -> u64,
) -> Result<InitOutcome, CheckpointError> {
    let first = init_store(root, project_id, root_id, &now_epoch_ms)?;
    if !first.created {
        return Ok(first);
    }
    let mut object = first.store.config().value().clone();
    object.set("schema_version", JsonValue::from("1.0"));
    write_config(first.store.publisher(), &object)?;
    drop(first.store);
    let again = init_store(root, project_id, root_id, &now_epoch_ms)?;
    Ok(InitOutcome {
        store: again.store,
        created: true,
    })
}

/// Rewrite `store.json` with a new `schema_version`, durably and re-stamped
/// (`ckpt upgrade`). The caller holds the store lock.
pub(crate) fn write_schema_version(
    publisher: &Publisher,
    current: &StoreConfig,
    version: &str,
) -> Result<(), CheckpointError> {
    let mut object = current.value().clone();
    object.set("schema_version", JsonValue::from(version));
    write_config(publisher, &object)?;
    Ok(())
}

/// Rewrite `store.json` with a new `retention.removed_worktree_days`, as
/// [`write_schema_version`] does it. A bad value there is replaced.
pub(crate) fn write_removed_worktree_days(
    publisher: &Publisher,
    current: &StoreConfig,
    days: JsonValue,
) -> Result<(), CheckpointError> {
    let mut object = current.value().clone();
    let retention = object.get("retention").and_then(JsonValue::as_object);
    if retention.is_none() {
        // Refuses one that is no object.
        current.removed_worktree_days(&publisher.paths().root.to_string_lossy())?;
    }
    let mut retention = retention.cloned().unwrap_or_default();
    retention.set(checkpoint_format::config::REMOVED_WORKTREE_DAYS, days);
    object.set("retention", JsonValue::Object(retention));
    write_config(publisher, &object).map(drop)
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
    // PINNED PARENT AUTHORITY FIRST: no ambient mutation
    // happens before a rooted handle pins the parent of the store root.
    let normalized = normalize_absolute_lexical(root)?;
    let store_rooted = acquire_store_root(&normalized, probe, None)?;
    // The publisher opens the NORMALIZED path: a raw traversal form
    // ("a/../store") would fail its ambient open on components the
    // normalization legitimately erased. The identity cross-check below
    // still proves both opens saw the same directory.
    let publisher = Publisher::open_after_init_admission(&normalized)?;
    // Close the check-to-use window between creating/opening the store root
    // through the parent authority and the publisher's own root open (§4):
    // a name swapped in between must not redirect publication.
    if publisher.rooted().identity() != store_rooted.identity() {
        return Err(root_identity_changed(
            root,
            "between authority acquisition and publisher open",
        ));
    }
    drop(store_rooted);
    let paths = publisher.paths().clone();

    let root_str = root.display().to_string();
    let load = |publisher: &Publisher| -> Result<Option<JsonObject>, CheckpointError> {
        let bytes = match publisher
            .rooted()
            .read_file_bounded(STORE_FILE, ByteBudget::STORE_CONFIG)?
        {
            None => return Ok(None),
            Some(bytes) => bytes,
        };
        // A lossy UTF-8 read would change content; the format crate's
        // parser refuses invalid UTF-8 instead.
        let text = String::from_utf8(bytes).map_err(|_| json_invalid_utf8())?;
        let config = decode_config(&text, &root_str)?;
        assert_store_ownership(&config, project_id, root_id, &root_str)?;
        Ok(Some(config.value().clone()))
    };

    // An existing store.json is checked before anything is created inside
    // the store, so a store this binary cannot read (a future schema, a
    // different layout) is refused untouched.
    load(&publisher)?;

    // The four working directories; quarantine/ deliberately NOT created
    // (it appears only after an actual quarantine).
    {
        let rooted = publisher.rooted();
        for dir in ["objects", "records", "heads", "tmp"] {
            rooted.ensure_dir_all(dir)?;
        }
        // Confirm layout entries and any config already visible after a
        // failed publication before relying on them.
        #[cfg(unix)]
        rooted.sync_directory("")?;
    }
    #[cfg(test)]
    probe.on_layout_synced();

    let mut current = load(&publisher)?;
    let mut created = false;

    // THE PRE-LOCK READ IS DONE. Everything that can go wrong with bootstrap
    // goes wrong in the window that opens here, so the window has a NAME
    // (see crate::lock::pause_point; the seam name is registered there).
    crate::lock::pause_point("open-store:pre-lock-read");

    if needs_bootstrap(current.as_ref()) {
        // THE LOSER WAITS FOR THE WINNER RATHER THAN FAILING
        // bounded deadline, retry ONLY lock/held,
        // 25 ms backoff, config re-read between attempts.
        let deadline =
            Instant::now() + Duration::from_millis(crate::lock::DEFAULT_BOOTSTRAP_WAIT_MS);
        while needs_bootstrap(current.as_ref()) {
            // BOOTSTRAP IS A WRITE, SO IT TAKES THE LOCK LIKE EVERY OTHER
            // WRITE — the real cross-platform lock now.
            // The 5 s wait is this loop's (config re-read between
            // attempts), not the verbs' `--lock-timeout`: each attempt is a
            // single, immediate try.
            let outcome = crate::lock::with_bootstrap_lock(&paths.root, |_lock| {
                // RE-READ UNDER THE LOCK. Whoever held it before us may have
                // just created this store, and THEIR config is the
                // authoritative one
                // (MUTANT:bootstrap-stale-read).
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
                            // No config to be found. That is a fresh store
                            // only if nothing else is here: otherwise it is a
                            // store that LOST its config, and a new one would
                            // carry a new KDF salt, making every sealed ENV
                            // value keyed to the old salt unreadable for good.
                            refuse_unless_only_an_unfinished_init(&paths.root, &root_str)?;
                            current = Some(write_config(
                                &publisher,
                                &fresh_config(project_id, root_id, now_epoch_ms())?,
                            )?);
                            wrote = true;
                        }
                        Some(mut config) => {
                            // A missing KDF salt is only safe to mint on a store that
                            // has never written a checkpoint.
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
                            // it has no records yet.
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
                    // real lock failure.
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
    #[cfg(unix)]
    if !created {
        // A concurrent writer can rename the config after our initial
        // barriers. Confirm its directory entry after observing the config.
        // write_config already synced the directory for our own renames.
        let rooted = publisher.rooted();
        acquire_store_root(&normalized, &(), Some(rooted.identity()))?;
        rooted.sync_directory("")?;
    }
    Ok(InitOutcome {
        store: InitializedStore { publisher, config },
        created,
    })
}

/// What a half-finished `init` of its own leaves in a store directory: the
/// four working directories, empty, scratch files in `tmp/`, and the lock
/// files it is holding. Anything else means a store that already existed.
fn refuse_unless_only_an_unfinished_init(
    root: &Path,
    root_str: &str,
) -> Result<(), CheckpointError> {
    let damaged = |what: String| {
        checkpoint_format::error::refusal(
            "store/config-unreadable",
            format!(
                "the store at {root_str} has lost its {STORE_FILE} ({what}); it is not a new \
                 store. Nothing was written. Restore {STORE_FILE} from a backup or from a copy of \
                 the store: a new one would carry a new key salt and sealed environment values \
                 could no longer be opened"
            ),
            JsonObject::from([
                ("root", JsonValue::from(root_str)),
                (
                    "file",
                    JsonValue::from(root.join(STORE_FILE).display().to_string()),
                ),
            ]),
        )
    };
    let entries = std::fs::read_dir(root)
        .map_err(|err| damaged(format!("its directory cannot be read: {err}")))?;
    for entry in entries {
        let entry = entry.map_err(|err| damaged(format!("its directory cannot be read: {err}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry
            .file_type()
            .map_err(|err| damaged(format!("{name} cannot be examined: {err}")))?;
        match name.as_str() {
            crate::lock::LOCK_FILE | crate::lock::GUARD_FILE => {}
            "tmp" if kind.is_dir() => {
                // Scratch: plain files only.
                for scratch in std::fs::read_dir(entry.path())
                    .map_err(|err| damaged(format!("tmp cannot be read: {err}")))?
                {
                    let scratch =
                        scratch.map_err(|err| damaged(format!("tmp cannot be read: {err}")))?;
                    let is_file = scratch.file_type().is_ok_and(|t| t.is_file());
                    if !is_file {
                        return Err(damaged("tmp holds more than scratch files".to_string()));
                    }
                }
            }
            "objects" | "records" | "heads" if kind.is_dir() => {
                // Created empty by init: any entry at all is a store's content.
                let mut inside = std::fs::read_dir(entry.path())
                    .map_err(|err| damaged(format!("{name} cannot be read: {err}")))?;
                if inside.next().is_some() {
                    return Err(damaged(format!("{name}/ holds data")));
                }
            }
            other => return Err(damaged(format!("{other} is there"))),
        }
    }
    Ok(())
}

pub use crate::time::iso_ms_utc;

#[cfg(test)]
#[path = "init/tests.rs"]
mod tests;
