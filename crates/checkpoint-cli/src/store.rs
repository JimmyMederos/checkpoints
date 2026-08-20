//! Store resolution and env-key loading for the read-only CLI.
//!
//! DIVERGENCE (documented in the crate docs): the JS `resolveStore` opens the
//! store through `openStore`, which MINTS a missing store as a side effect.
//! This binary writes nothing, ever, so an absent `store.json` is the
//! `cli/no-project` refusal instead — the same refusal the JS prints when no
//! project id can be found, never a silently-created empty store.

use std::path::{Component, PathBuf};

use checkpoint_format::config::{assert_store_ownership, decode_config, StoreConfig, STORE_FILE};
use checkpoint_format::error::{refusal, CheckpointError};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::b64::decode_lenient;
use checkpoint_integrity::envelope::{
    key_from_passphrase, StaticKeyProvider, DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R,
};

use crate::args::ParsedArgs;

pub const DEFAULT_STORE_DIR: &str = ".checkpoints";
pub const KEY_ID: &str = "checkpoint-env";
pub const KEY_VERSION: i64 = 1;
/// The variable that carries the sealing key.
pub const ENV_KEY_VAR: &str = "CHECKPOINT_ENV_KEY";

/// Test-only clock override (`CHECKPOINT_RS_NOW_MS`, epoch milliseconds).
/// The history window, the graph's age verdicts and the reachability horizon
/// all take an injected `now`; this variable is how the integration tests pin
/// it. It is NOT part of the operator surface: an unparseable value becomes
/// NaN, and every consumer refuses a non-finite clock loudly.
pub const NOW_VAR: &str = "CHECKPOINT_RS_NOW_MS";

/// `path.resolve(store ?? ".checkpoints")` — lexical only (no symlink
/// resolution), relative to the process cwd.
pub fn resolve_store_root(flags: &ParsedArgs) -> std::io::Result<PathBuf> {
    let raw = flags.flag("store").unwrap_or(DEFAULT_STORE_DIR);
    let path = PathBuf::from(raw);
    let joined = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Lexical `..`: pops the last normal component; at the root it
                // is kept by `components()` only as a leading `..`, which an
                // absolute path never has.
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// The injected clock: the test hook when set, else the wall clock.
pub fn now_ms() -> f64 {
    if let Ok(raw) = std::env::var(NOW_VAR) {
        return raw.trim().parse::<f64>().unwrap_or(f64::NAN);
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

/// `resolveStore(flags, { requireProject: true })` minus the minting. Every
/// verb this binary carries requires a project, so the hint-read and refusal
/// are unconditional.
pub fn resolve_store(flags: &ParsedArgs) -> Result<OpenedStore, CliError> {
    let root = resolve_store_root(flags)?;
    let root_display = root.to_string_lossy().to_string();

    // The config is a store member: read it through the rooted handle under
    // the store-config budget (F-4/F-12). A symlinked `store.json` is a typed
    // `fs/type-mismatch` refusal, never followed out of the root.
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
            return Err(refusal(
                "cli/no-project",
                "no store here yet — run `checkpoint init --project <id>` first",
                JsonObject::from([("store", JsonValue::from(root_display.as_str()))]),
            )
            .into());
        }
        Err(err) => return Err(err.into()),
    };

    // The project-id HINT tolerates an unparseable file exactly as the JS
    // catch does; `decode_config` below then refuses the same file loudly,
    // so the tolerance cannot turn a corrupt store into a usable one.
    let hinted = checkpoint_format::parse_json(&text).ok();
    let project_id = flags
        .flag("project")
        .map(str::to_string)
        .or_else(|| {
            hinted
                .as_ref()
                .and_then(JsonValue::as_object)
                .and_then(|o| o.get("project_id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .ok_or_else(|| {
            refusal(
                "cli/no-project",
                "no store here yet — run `checkpoint init --project <id>` first",
                JsonObject::from([("store", JsonValue::from(root_display.as_str()))]),
            )
        })?;

    let config = decode_config(&text, &root_display)?;
    // OWNERSHIP ON THE READ SIDE. The JS CLI opens with `rootId = projectId`
    // and so refuses any store minted with a distinct root id — including the
    // conformance corpus, whose generator passed `conformance/root`
    // explicitly. A read-only binary merges nothing and writes nothing, so the
    // check that survives here is the one with teeth: an EXPLICIT `--project`
    // that disagrees with the config refuses `store/foreign-store` (with the
    // config's own root id as the wanted one, since this surface never names
    // one). Without `--project`, the integrity-stamped config speaks for
    // itself. Flagged to the conductor as a candidate ruling.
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

/// `loadKeyProvider(flags, kdf)`: exactly 32 raw bytes is a real key;
/// anything else is stretched with scrypt against the store's own salt,
/// because 32 typed characters are not 32 bytes of entropy and using them raw
/// would be a password wearing a key's clothes.
pub fn load_key_provider(
    flags: &ParsedArgs,
    config: &StoreConfig,
) -> Result<Option<StaticKeyProvider>, CliError> {
    let file = flags.flag("key-file");
    let inline = std::env::var(ENV_KEY_VAR).ok();

    let (material, derivation): (Vec<u8>, &str) = if let Some(file) = file {
        let raw = std::fs::read(file)?;
        if raw.len() == 32 {
            (raw, "raw")
        } else {
            // `raw.toString("utf8")` — invalid sequences become U+FFFD, as
            // Node's lossy decode does.
            let text = String::from_utf8_lossy(&raw).trim().to_string();
            (stretch(&text, config)?, "scrypt")
        }
    } else if let Some(inline) = inline.filter(|s| !s.is_empty()) {
        let trimmed = inline.trim();
        let decoded = decode_lenient(trimmed);
        if decoded.len() == 32 {
            (decoded, "raw")
        } else {
            (stretch(trimmed, config)?, "scrypt")
        }
    } else {
        return Ok(None);
    };

    if material.len() != 32 {
        return Err(refusal(
            "cli/bad-key",
            format!("derived env key must be 32 bytes; got {}", material.len()),
            JsonObject::from([
                ("length", JsonValue::Int(material.len() as i64)),
                ("derivation", JsonValue::from(derivation)),
            ]),
        )
        .into());
    }
    Ok(Some(StaticKeyProvider::new().insert(
        KEY_ID,
        &KEY_VERSION.to_string(),
        &material,
    )))
}

/// `keyFromPassphrase(text, Buffer.from(kdf.salt, "base64"), kdf)` — the
/// store's own KDF block supplies salt and cost parameters.
fn stretch(passphrase: &str, config: &StoreConfig) -> Result<Vec<u8>, CliError> {
    let kdf = config
        .settings()
        .and_then(|s| s.get("env_key_kdf"))
        .and_then(JsonValue::as_object)
        .ok_or_else(|| {
            // Only reachable on a hand-made or corrupt store: `openStore`
            // mints this block and the integrity stamp guards it.
            refusal(
                "cli/bad-key",
                "the store config carries no settings.env_key_kdf block to stretch the key against",
                JsonObject::new(),
            )
        })?;
    let salt = kdf
        .get("salt")
        .and_then(JsonValue::as_str)
        .map(decode_lenient)
        .unwrap_or_default();
    let n = kdf
        .get("N")
        .and_then(JsonValue::as_int)
        .map(|v| v as u64)
        .unwrap_or(DEFAULT_SCRYPT_N);
    let r = kdf
        .get("r")
        .and_then(JsonValue::as_int)
        .map(|v| v as u32)
        .unwrap_or(DEFAULT_SCRYPT_R);
    let p = kdf
        .get("p")
        .and_then(JsonValue::as_int)
        .map(|v| v as u32)
        .unwrap_or(DEFAULT_SCRYPT_P);
    Ok(key_from_passphrase(passphrase, &salt, n, r, p)?)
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
