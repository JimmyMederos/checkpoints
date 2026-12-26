//! `ckpt upgrade`: bring an older store to the schema this engine writes.
//!
//! Schema 2 added packs. Schema 3 admits split file lists and automatic
//! protection. Only an explicit upgrade may retire older binaries, which
//! refuse to open a newer major (`store/unknown-schema-major`).
//!
//! Under the store lock the upgrade
//!
//! 1. rewrites `store.json` with `schema_version` 3.0, durably (a crash leaves
//!    the old file or the new one, never a torn one; either opens);
//! 2. with `repack`, moves the small loose objects into packs
//!    ([`Publisher::repack_loose`]: packs durable, every object read back from
//!    its pack and re-hashed, and only then the loose files removed).
//!
//! The schema is bumped FIRST on purpose: a 3.0 store with loose objects is
//! ordinary (large objects always stay loose), whereas packs in a
//! 1.x store would be invisible to the old binaries that still open it. Every
//! step is idempotent; the command can be run again after a crash and finishes
//! the job. `dry_run` takes no lock, writes nothing and reads no object.

use std::path::{Path, PathBuf};

use checkpoint_format::config::{decode_config, StoreConfig, STORE_FILE, STORE_SCHEMA_VERSION};
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};

use crate::publish::{repack_inventory, Publisher, RepackReport};

pub use checkpoint_format::seam::UPGRADE_CRASH_POINTS;

/// What to do to which store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeRequest {
    pub root: PathBuf,
    /// Also move small loose objects into packs.
    pub repack: bool,
    /// Report what would happen; take no lock and write nothing.
    pub dry_run: bool,
}

/// What an upgrade did (or, on a dry run, would do).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeOutcome {
    pub from_schema: String,
    pub to_schema: String,
    /// `store.json` was rewritten (dry run: would be).
    pub schema_rewritten: bool,
    pub repack_requested: bool,
    pub dry_run: bool,
    /// The loose-object census, and (when not a dry run) the repack result.
    pub objects: RepackReport,
}

impl UpgradeOutcome {
    /// The machine payload (`--json`).
    pub fn payload(&self) -> JsonObject {
        let strings = |rows: &[String]| {
            JsonValue::Array(rows.iter().map(|r| JsonValue::from(r.as_str())).collect())
        };
        let count = |n: usize| JsonValue::Int(n as i64);
        JsonObject::from([
            (
                "action",
                JsonValue::from(if self.dry_run {
                    "dry-run"
                } else if self.schema_rewritten || self.objects.repacked > 0 {
                    "upgraded"
                } else {
                    "unchanged"
                }),
            ),
            ("from_schema", JsonValue::from(self.from_schema.as_str())),
            ("to_schema", JsonValue::from(self.to_schema.as_str())),
            ("schema_rewritten", JsonValue::Bool(self.schema_rewritten)),
            ("repack", JsonValue::Bool(self.repack_requested)),
            ("dry_run", JsonValue::Bool(self.dry_run)),
            ("loose_objects", count(self.objects.loose_total)),
            ("small_loose_objects", count(self.objects.small)),
            (
                "small_loose_bytes",
                JsonValue::Int(self.objects.small_bytes as i64),
            ),
            ("large_loose_objects", count(self.objects.large)),
            ("packs", strings(&self.objects.packs)),
            ("repacked_objects", count(self.objects.repacked)),
            ("loose_removed", count(self.objects.removed)),
            ("damaged", strings(&self.objects.damaged)),
            ("unrecognised", strings(&self.objects.unrecognised)),
        ])
    }
}

/// Set how long `gc` keeps the saves of a removed worktree: a number of days in the
/// range of `removed_worktree_days`, or "never". The rest of `store.json` stays.
pub fn keep_removed_worktrees(root: &Path, days: JsonValue) -> Result<(), CheckpointError> {
    crate::lock::with_lock(root, "protect", |_lock| {
        let publisher = Publisher::open(root)?;
        let config = read_config(root, publisher.rooted())?;
        crate::init::write_removed_worktree_days(&publisher, &config, days)
    })
}

/// The checked `store.json` of the store `root`.
pub fn read_config(
    root: &Path,
    authority: &PlatformRootedDir,
) -> Result<StoreConfig, CheckpointError> {
    let root = root.display().to_string();
    let bytes = authority
        .read_file_bounded(STORE_FILE, ByteBudget::STORE_CONFIG)?
        .ok_or_else(|| {
            checkpoint_format::error::refusal(
                "store/no-config",
                format!("{root} has no store.json; this is not a checkpoint store"),
                JsonObject::from([("root", JsonValue::from(root.as_str()))]),
            )
        })?;
    let text = String::from_utf8(bytes).map_err(|_| {
        checkpoint_format::error::refusal(
            "json/invalid-utf8",
            "input is not valid UTF-8",
            JsonObject::from([("path", JsonValue::from(root.as_str()))]),
        )
    })?;
    decode_config(&text, &root)
}

/// Preserve the exact version of any supported minor of the latest major.
fn schemas(config: &StoreConfig) -> (&str, &str) {
    let from = config.schema_version().unwrap_or("?");
    let to = if config.allows_protection() {
        from
    } else {
        STORE_SCHEMA_VERSION
    };
    (from, to)
}

/// Upgrade (or, with `dry_run`, describe the upgrade of) one store. Waits for
/// the store lock under the caller's lock-wait policy.
pub fn upgrade_store(request: &UpgradeRequest) -> Result<UpgradeOutcome, CheckpointError> {
    if request.dry_run {
        let authority = PlatformRootedDir::open(&request.root)?;
        let config = read_config(&request.root, &authority)?;
        let (from, to) = schemas(&config);
        let objects = if request.repack {
            repack_inventory(&authority)?
        } else {
            RepackReport::default()
        };
        return Ok(UpgradeOutcome {
            from_schema: from.to_string(),
            to_schema: to.to_string(),
            schema_rewritten: from != to,
            repack_requested: request.repack,
            dry_run: true,
            objects,
        });
    }
    crate::lock::with_lock(&request.root, "upgrade", |lock| {
        let publisher = Publisher::open(&request.root)?;
        let config = read_config(&request.root, publisher.rooted())?;
        let (from, to) = schemas(&config);
        let publisher = if from != to {
            crate::init::write_schema_version(&publisher, &config, to)?;
            crate::seam::crash_point("upgrade:config-written-nothing-repacked");
            // A fresh publisher: whether packs may be written is read from
            // store.json once, and it just changed.
            Publisher::open(&request.root)?
        } else {
            publisher
        };
        let objects = if request.repack {
            publisher.repack_loose(lock)?
        } else {
            RepackReport::default()
        };
        Ok(UpgradeOutcome {
            from_schema: from.to_string(),
            to_schema: to.to_string(),
            schema_rewritten: from != to,
            repack_requested: request.repack,
            dry_run: false,
            objects,
        })
    })
}
