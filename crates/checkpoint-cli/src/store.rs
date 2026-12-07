//! Store resolution and env-key loading for the read-only CLI.
//!
//! Opening never mints a store (see the crate docs): this binary writes
//! nothing here, so an absent `store.json` is the `cli/no-project`
//! refusal — never a silently-created empty store.

use std::path::{Path, PathBuf};

use crate::args::ParsedArgs;
use crate::discover;
use checkpoint_format::config::{assert_store_ownership, decode_config, StoreConfig, STORE_FILE};
use checkpoint_format::error::{refusal, CheckpointError};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::store::StoreReader;

pub const DEFAULT_STORE_DIR: &str = ".checkpoints";
/// Name of the test-only clock override (`CHECKPOINT_RS_NOW_MS`, epoch
/// milliseconds), kept as a public name for callers that set it in tests.
/// It is read only in builds with the `test-seams` feature (see
/// [`checkpoint_format::seam::test_now_ms`]); an unparseable value becomes
/// NaN, and every consumer refuses a non-finite clock loudly.
pub const NOW_VAR: &str = "CHECKPOINT_RS_NOW_MS";

/// The injected clock: the `test-seams` hook (`CHECKPOINT_RS_NOW_MS`) when
/// compiled in and set, else the wall clock.
pub fn now_ms() -> f64 {
    if let Some(now) = checkpoint_format::seam::test_now_ms() {
        return now;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(f64::NAN)
}

pub struct OpenedStore {
    pub root: PathBuf,
    pub store: StoreReader,
    pub config: StoreConfig,
}

/// Advisory init probe. Parse/decode failures are intentionally retained for
/// the authoritative initializer, which owns the established layout-prefix
/// consequence before config refusal. Only an integrity-validated config may
/// supply a legacy stored root identity.
pub(crate) struct InitHint {
    pub(crate) project_id: Option<String>,
    pub(crate) config: Option<StoreConfig>,
}

pub(crate) fn init_hint(root: &Path) -> Result<InitHint, CliError> {
    let none = || InitHint {
        project_id: None,
        config: None,
    };
    match std::fs::symlink_metadata(root) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(none()),
        Err(_) => return Ok(none()),
    }
    let root_display = root.to_string_lossy().to_string();
    let store_fs = checkpoint_history::StoreFs::open(root);
    let Some(bytes) =
        (match store_fs.read_file(STORE_FILE, checkpoint_history::ByteBudget::STORE_CONFIG) {
            Ok(bytes) => bytes,
            Err(_) => return Ok(none()),
        })
    else {
        return Ok(none());
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(none());
    };
    let project_id = checkpoint_format::parse_json(&text)
        .ok()
        .and_then(JsonValue::into_object)
        .and_then(|object| {
            object
                .get("project_id")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        });
    let config = decode_config(&text, &root_display).ok();
    Ok(InitHint { project_id, config })
}

/// `resolveStore(flags, { requireProject: true })` minus the minting. Every
/// verb this binary carries requires a project, so the hint-read and refusal
/// are unconditional.
pub fn resolve_store(flags: &ParsedArgs) -> Result<OpenedStore, CliError> {
    let location = locate_store(flags)?;
    if let Some((start, stopped)) = &location.not_found {
        return Err(discover::not_found_refusal(start, stopped));
    }
    let root = location.path;
    let root_display = root.to_string_lossy().to_string();

    // The config is a store member: read it through the rooted handle under
    // the CALIBRATED store-config budget. A symlinked
    // `store.json` is a typed `fs/type-mismatch` refusal, never followed out
    // of the root. An oversized one is `fs/budget-exceeded` whose message
    // names the operator override path — `StoreFs` applies the
    // `CHECKPOINT_RS_BUDGET_OVERRIDES` policy, so a valid historical config
    // over the calibrated 4 MiB default is admitted by explicit operator
    // choice, never unreadable-by-default-with-no-way-through.
    let text = match checkpoint_history::StoreFs::open(&root)
        .read_file(STORE_FILE, checkpoint_history::ByteBudget::STORE_CONFIG)
    {
        Ok(Some(bytes)) => String::from_utf8(bytes).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "store.json is not valid UTF-8",
            )
        })?,
        // NEVER MINT. An absent store.json is the no-store refusal, and an
        // UNREADABLE one is an error in its own right — it must not read as
        // "no store here yet" (the same absent-vs-unreadable law the head
        // store carries).
        Ok(None) => {
            // A directory that is there but holds no config is a damaged (or
            // half-made) store, not an absent one: it must never send the
            // person to `init`, which would not mend it.
            if std::fs::symlink_metadata(&root).is_ok() {
                return Err(config_unreadable(
                    &root,
                    "there is no store.json in it (the store is damaged or was never finished)",
                ));
            }
            return Err(refusal(
                "cli/no-project",
                "no store here yet — run `ckpt init --project <id>` first",
                JsonObject::from([("store", JsonValue::from(root_display.as_str()))]),
            )
            .into());
        }
        Err(err) => return Err(err.into()),
    };

    // A config that is not JSON is `store/config-unreadable` (decode_config
    // says so); one that is JSON but not an object, or names no project, is
    // the same damage and gets the same refusal, whatever `--project` says.
    let hinted = match checkpoint_format::parse_json(&text) {
        Ok(value) => value,
        Err(_) => {
            decode_config(&text, &root_display)?;
            return Err(config_unreadable(&root, "it is not valid JSON"));
        }
    };
    let Some(object) = hinted.as_object() else {
        return Err(config_unreadable(&root, "it is not a JSON object"));
    };
    let Some(stored_project) = object.get("project_id").and_then(JsonValue::as_str) else {
        return Err(config_unreadable(&root, "it names no project_id"));
    };
    let project_id = flags
        .flag("project")
        .map_or_else(|| stored_project.to_string(), str::to_string);
    let config = decode_config(&text, &root_display)?;

    // OWNERSHIP ON THE READ SIDE. A store minted with a distinct root id
    // (like the conformance corpus, whose generator passed
    // `conformance/root` explicitly) must still open here: a read-only
    // binary merges nothing and writes nothing, so the
    // check that survives here is the one with teeth: an EXPLICIT `--project`
    // that disagrees with the config refuses `store/foreign-store` (with the
    // config's own root id as the wanted one, since this surface never names
    // one). Without `--project`, the integrity-stamped config speaks for
    // itself.
    if flags.flag("project").is_some() {
        assert_store_ownership(
            &config,
            &project_id,
            config.root_id().unwrap_or(""),
            &root_display,
        )?;
    }

    Ok(OpenedStore {
        store: StoreReader::new(&root),
        config,
        root,
    })
}

/// `store/config-unreadable` for a store directory whose `store.json` cannot
/// be used: names the file, says why, and says what to do (never `init`).
fn config_unreadable(root: &Path, why: &str) -> CliError {
    let file = root.join(STORE_FILE);
    refusal(
        "store/config-unreadable",
        format!(
            "the store at {} is damaged: {} — {why}. Nothing was done. Restore {} from a \
             backup or from a copy of the store; `ckpt verify --store <copy>` tells whether \
             a copy is intact",
            root.display(),
            file.display(),
            STORE_FILE
        ),
        JsonObject::from([
            ("root", JsonValue::from(root.display().to_string())),
            ("file", JsonValue::from(file.display().to_string())),
        ]),
    )
    .into()
}

/// The CLI's one error type: everything the top-level reporter prints is
/// either a typed refusal (`CheckpointError`, from any crate) or a raw I/O
/// failure from the history nucleus.
#[derive(Debug)]
pub enum CliError {
    Checkpoint(CheckpointError),
    History(checkpoint_history::error::Error),
}

impl From<CheckpointError> for CliError {
    fn from(err: CheckpointError) -> Self {
        CliError::Checkpoint(err)
    }
}

impl From<checkpoint_history::error::Error> for CliError {
    fn from(err: checkpoint_history::error::Error) -> Self {
        match err {
            checkpoint_history::error::Error::Checkpoint(e) => CliError::Checkpoint(e),
            other => CliError::History(other),
        }
    }
}

impl From<std::io::Error> for CliError {
    fn from(err: std::io::Error) -> Self {
        CliError::History(err.into())
    }
}

impl CliError {
    /// The refusal, when this error is one.
    pub fn checkpoint(&self) -> Option<&CheckpointError> {
        match self {
            CliError::Checkpoint(e) => Some(e),
            CliError::History(checkpoint_history::error::Error::Checkpoint(e)) => Some(e),
            CliError::History(_) => None,
        }
    }
}

mod keys;
mod location;

pub(crate) use keys::preflight_key_input;
pub use keys::{
    load_key_provider, EnvKeyProvider, ENV_KEY_VAR, KEY_ID, KEY_VERSION, NO_LEGACY_KEYS_VAR,
};
pub(crate) use location::{announced_store, default_tree_root, locate_store};
pub use location::{explicit_store_root, resolve_store_root};

#[cfg(test)]
mod tests;
