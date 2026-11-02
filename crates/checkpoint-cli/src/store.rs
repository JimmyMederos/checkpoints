//! Store resolution and env-key loading for the read-only CLI.
//!
//! Opening never mints a store (see the crate docs): this binary writes
//! nothing here, so an absent `store.json` is the `cli/no-project`
//! refusal — never a silently-created empty store.

use std::path::{Component, Path, PathBuf};

use checkpoint_format::config::{assert_store_ownership, decode_config, StoreConfig, STORE_FILE};
use checkpoint_format::error::{refusal, CheckpointError};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::b64::decode_lenient;
use checkpoint_integrity::envelope::{
    key_from_passphrase, StaticKeyProvider, DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R,
};

use crate::args::ParsedArgs;
use crate::discover::{self, Origin, Search, StoreLocation};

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
/// resolution), relative to the process cwd. This is the store a command
/// uses when nothing is searched for: `--store`, else `.checkpoints` in the
/// working directory. `ckpt init` is the one command that always takes this
/// answer, because it creates a store where it stands.
pub fn explicit_store_root(flags: &ParsedArgs) -> std::io::Result<PathBuf> {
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

/// Which store a command works on, and how it was chosen.
///
/// `--store` is taken as written. Without it the store is the nearest
/// `.checkpoints` found by walking up from the working directory (see
/// [`crate::discover`] for where the walk stops), and when there is none the
/// answer is the old default, `.checkpoints` in the working directory, with
/// `not_found` saying what was searched.
pub(crate) fn locate_store(flags: &ParsedArgs) -> Result<StoreLocation, CliError> {
    if flags.flag("store").is_some() {
        return Ok(StoreLocation {
            path: explicit_store_root(flags)?,
            origin: Origin::Flag,
            not_found: None,
        });
    }
    let cwd = std::env::current_dir()?;
    let homes = discover::home_dirs();
    let search = discover::search(&cwd, &homes)?;
    if let Some(location) = marker_store(flags, &search)? {
        return Ok(location);
    }
    match search {
        Search::Found(found) => {
            if let Some(refusal) = discover::home_store_refusal(&found, &cwd, &homes) {
                return Err(refusal);
            }
            Ok(StoreLocation {
                path: found.store.clone(),
                origin: Origin::Found(found),
                not_found: None,
            })
        }
        Search::NotFound { start, stopped, .. } => Ok(StoreLocation {
            path: explicit_store_root(flags)?,
            origin: Origin::Default,
            not_found: Some((start, stopped)),
        }),
    }
}

/// A `ckpt ws` command run inside a workspace tree uses the store that tree's
/// marker names, as `ckpt ws status` does: a sibling worktree has no
/// `.checkpoints` above it, and one that does may sit inside some other
/// project. The marker counts only when the walk passed it before reaching a
/// store (a marker beside the store is the project directory's own), and only
/// for the `ws` verbs: `ckpt save` there is refused, not redirected. The walk
/// that met the marker kept its usual limits (filesystem boundary, home). A
/// marker that cannot be parsed refuses rather than being skipped.
fn marker_store(flags: &ParsedArgs, search: &Search) -> Result<Option<StoreLocation>, CliError> {
    if flags.command != "ws" {
        return Ok(None);
    }
    let tree = match search {
        Search::Found(found) => found
            .workspace_tree
            .as_ref()
            .filter(|tree| **tree != found.holder),
        Search::NotFound { workspace_tree, .. } => workspace_tree.as_ref(),
    };
    let Some(tree) = tree else {
        return Ok(None);
    };
    Ok(
        checkpoint_workspace::workspace_store(tree)?.map(|store| StoreLocation {
            path: store,
            origin: Origin::Marker(tree.clone()),
            not_found: None,
        }),
    )
}

/// The store path a command works on (see [`locate_store`]). Never fails for
/// a missing store; opening it does.
pub fn resolve_store_root(flags: &ParsedArgs) -> Result<PathBuf, CliError> {
    Ok(locate_store(flags)?.path)
}

/// The store a mutating verb acted on, when it was found by walking up from
/// somewhere other than where it sits, and so is not what the person typed or
/// is standing in. Those verbs name it in their receipt.
pub(crate) fn announced_store(flags: &ParsedArgs) -> Option<PathBuf> {
    let mutating = match flags.command.as_str() {
        "save" | "fork" | "delete" | "overwrite" | "undo" | "redo" | "load" | "take"
        | "restore-files" | "gc" | "upgrade" => true,
        "ws" => matches!(
            flags.positional.first().map(String::as_str),
            Some("adopt" | "save" | "release" | "reclaim")
        ),
        _ => false,
    };
    if !mutating {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let location = locate_store(flags).ok()?;
    match location.origin {
        Origin::Found(found) if found.holder != cwd => Some(found.store),
        Origin::Marker(_) => Some(location.path),
        _ => None,
    }
}

/// The working tree a read-only comparison (`diff`, `prove`) defaults to when
/// `--root` is not given: the project directory when the store was found by
/// walking up, so that `ckpt diff` in `src/` compares the project and not
/// the fragment; otherwise the working directory. Inside a workspace tree it
/// is the working directory, which is the tree the person is in.
pub(crate) fn default_tree_root(flags: &ParsedArgs) -> Result<PathBuf, CliError> {
    if let Origin::Found(found) = locate_store(flags)?.origin {
        if found.workspace_tree.is_none() {
            return Ok(found.holder);
        }
    }
    Ok(std::env::current_dir()?)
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

/// External key material captured before any init effect. The bytes/string
/// are retained so a successful preflight cannot turn into a later pathname
/// race or mutation-before-key-read failure.
pub(crate) enum KeyInput {
    None,
    File(Vec<u8>),
    Environment(String),
}

pub(crate) fn preflight_key_input(flags: &ParsedArgs) -> Result<KeyInput, CliError> {
    if let Some(file) = flags.flag("key-file") {
        return Ok(KeyInput::File(std::fs::read(file)?));
    }
    Ok(std::env::var(ENV_KEY_VAR)
        .ok()
        .filter(|value| !value.is_empty())
        .map(KeyInput::Environment)
        .unwrap_or(KeyInput::None))
}

impl KeyInput {
    pub(crate) fn can_derive_before_init(&self, config: &StoreConfig) -> bool {
        match self {
            KeyInput::None => true,
            KeyInput::File(raw) if raw.len() == 32 => true,
            _ => config
                .settings()
                .and_then(|settings| settings.get("env_key_kdf"))
                .and_then(JsonValue::as_object)
                .is_some(),
        }
    }

    pub(crate) fn derive(
        &self,
        config: &StoreConfig,
    ) -> Result<Option<StaticKeyProvider>, CliError> {
        let (material, derivation): (Vec<u8>, &str) = match self {
            KeyInput::None => return Ok(None),
            KeyInput::File(raw) if raw.len() == 32 => (raw.clone(), "raw"),
            KeyInput::File(raw) => {
                let text = String::from_utf8_lossy(raw).trim().to_string();
                (stretch(&text, config)?, "scrypt")
            }
            KeyInput::Environment(inline) => {
                let trimmed = inline.trim();
                let decoded = decode_lenient(trimmed);
                if decoded.len() == 32 {
                    (decoded, "raw")
                } else {
                    (stretch(trimmed, config)?, "scrypt")
                }
            }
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

/// `loadKeyProvider(flags, kdf)`: exactly 32 raw bytes is a real key;
/// anything else is stretched with scrypt against the store's own salt,
/// because 32 typed characters are not 32 bytes of entropy and using them raw
/// would be a password wearing a key's clothes.
pub fn load_key_provider(
    flags: &ParsedArgs,
    config: &StoreConfig,
) -> Result<Option<StaticKeyProvider>, CliError> {
    preflight_key_input(flags)?.derive(config)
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
    // The cost parameters are untrusted (H128): a value that does not fit
    // its type refuses rather than wrapping (`-1 as u64`) or truncating
    // (`2^32 + 8 as u32` is 8); the derivation range-checks the rest.
    let n = kdf_param(kdf, "N", DEFAULT_SCRYPT_N)?;
    let r = kdf_param(kdf, "r", DEFAULT_SCRYPT_R)?;
    let p = kdf_param(kdf, "p", DEFAULT_SCRYPT_P)?;
    Ok(key_from_passphrase(passphrase, &salt, n, r, p)?)
}

/// One integer cost parameter of `settings.env_key_kdf`, absent = `default`.
fn kdf_param<T: TryFrom<i64>>(kdf: &JsonObject, key: &str, default: T) -> Result<T, CliError> {
    let Some(value) = kdf.get(key).and_then(JsonValue::as_int) else {
        return Ok(default);
    };
    T::try_from(value).map_err(|_| {
        refusal(
            "env/bad-kdf-params",
            format!("the store's key-derivation parameter {key} is out of range: {value}"),
            JsonObject::from([
                ("param", JsonValue::from(key)),
                ("value", JsonValue::Int(value)),
            ]),
        )
        .into()
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_format::{stamp_config, stringify_json};

    /// A temp dir removed on drop (tests unwind on failure, so Drop runs).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let path = std::env::temp_dir().join(format!(
                "checkpoint-cli-store-test-{tag}-{}-{}-{}",
                std::process::id(),
                {
                    // The clock alone is not unique (a coarse Windows timer gives two
                    // parallel tests the same reading); this counter is.
                    static COUNTER: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                },
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// Mint a valid store.json (integrity-stamped, schema 1.0) whose bytes
    /// are inflated to `pad` size by an unknown key — decode_config tolerates
    /// unknown keys exactly as the ECMAScript `JSON.parse` read does.
    fn mint_store(pad: usize) -> TempDir {
        let dir = TempDir::new("mint");
        let mut config = JsonObject::from([
            ("schema_version", JsonValue::from("1.0")),
            ("record_schema_version", JsonValue::from("1.0")),
            ("project_id", JsonValue::from("probe/project")),
            ("root_id", JsonValue::from("probe/project")),
            ("created_at", JsonValue::from("2026-08-21T00:00:00.000Z")),
        ]);
        if pad > 0 {
            config.set("probe_pad", JsonValue::from("c".repeat(pad)));
        }
        let stamped = stamp_config(&config).unwrap();
        let text = stringify_json(&JsonValue::Object(stamped)).unwrap();
        std::fs::write(dir.0.join(STORE_FILE), text).unwrap();
        dir
    }

    fn flags_for(store: &TempDir) -> ParsedArgs {
        crate::args::parse_args(&[
            "verify".to_string(),
            "--store".to_string(),
            store.0.to_string_lossy().into_owned(),
        ])
        .unwrap()
    }

    /// regression: a valid store.json ABOVE the old PROPOSED 1 MiB
    /// default but within the calibrated 4 MiB bound opens fine under
    /// defaults. An earlier implementation read such a config whole
    /// — it must not be unopenable here.
    #[test]
    fn config_above_old_default_within_calibrated_bound_opens() {
        let old_default = 1024 * 1024;
        let store = mint_store(old_default + 64 * 1024); // ~1.06 MiB padded
        let opened = resolve_store(&flags_for(&store)).unwrap();
        assert_eq!(opened.config.project_id(), Some("probe/project"));
    }

    /// regression: a valid store.json above the CALIBRATED 4 MiB bound
    /// is refused — typed, cannot-tell class, naming the operator override
    /// path (never damage, never a dead end).
    #[test]
    fn config_over_calibrated_bound_refuses_naming_the_override() {
        let calibrated = 4 * 1024 * 1024;
        let store = mint_store(calibrated + 1024);
        let err = match resolve_store(&flags_for(&store)) {
            Ok(_) => panic!("oversized config opened under defaults"),
            Err(err) => err,
        };
        let refusal = err
            .checkpoint()
            .expect("a typed refusal, not a raw io error");
        assert_eq!(refusal.code, "fs/budget-exceeded");
        assert!(
            refusal.message.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
            "{}",
            refusal.message
        );
        assert!(
            refusal.message.contains("store-config"),
            "{}",
            refusal.message
        );
    }

    /// regression: the same oversized config opens once the operator
    /// raises the named role. The env var is process-global and racy under
    /// parallel tests, so the explicit-policy door (`StoreFs::open_with_policy`)
    /// is what this test exercises — `StoreFs::open` differs only in reading
    /// that one variable.
    #[test]
    fn config_over_calibrated_bound_opens_under_operator_raised_budget() {
        let calibrated = 4 * 1024 * 1024;
        let store = mint_store(calibrated + 1024);
        let policy =
            checkpoint_history::BudgetPolicy::new().with_override("store-config", 8 * 1024 * 1024);
        let bytes = checkpoint_history::StoreFs::open_with_policy(&store.0, policy)
            .read_file(STORE_FILE, checkpoint_history::ByteBudget::STORE_CONFIG)
            .unwrap()
            .expect("present");
        assert!(bytes.len() > calibrated);
        let text = String::from_utf8(bytes).unwrap();
        let config = decode_config(&text, "probe").unwrap();
        assert_eq!(config.project_id(), Some("probe/project"));
    }

    /// H128: the scrypt cost parameters in `store.json` are untrusted. A
    /// value that does not fit its type refuses `env/bad-kdf-params`; it is
    /// never wrapped (`-1 as u64` asked scrypt for N = 2^64 - 1, a panic)
    /// or truncated (`2^32 + 8 as u32` silently derived with r = 8).
    #[test]
    fn out_of_range_kdf_parameters_in_the_config_refuse_typed() {
        for (key, value) in [("N", -1_i64), ("r", (1_i64 << 32) + 8), ("p", -1_i64)] {
            let mut kdf = JsonObject::from([
                ("algorithm", JsonValue::from("scrypt")),
                (
                    "salt",
                    JsonValue::from(checkpoint_integrity::b64::encode_standard(&[7u8; 16])),
                ),
                ("N", JsonValue::Int(1 << 10)),
                ("r", JsonValue::Int(8)),
                ("p", JsonValue::Int(1)),
            ]);
            kdf.set(key, JsonValue::Int(value));
            let config = JsonObject::from([
                ("schema_version", JsonValue::from("1.0")),
                ("record_schema_version", JsonValue::from("1.0")),
                ("project_id", JsonValue::from("probe/project")),
                ("root_id", JsonValue::from("probe/project")),
                ("created_at", JsonValue::from("2026-08-21T00:00:00.000Z")),
                (
                    "settings",
                    JsonValue::Object(JsonObject::from([("env_key_kdf", JsonValue::Object(kdf))])),
                ),
            ]);
            let text = stringify_json(&JsonValue::Object(stamp_config(&config).unwrap())).unwrap();
            let config = decode_config(&text, "probe").unwrap();
            let outcome = std::panic::catch_unwind(|| stretch("a passphrase", &config));
            let err = outcome
                .unwrap_or_else(|_| panic!("{key}={value} panicked"))
                .err()
                .unwrap_or_else(|| panic!("{key}={value} was accepted"));
            let CliError::Checkpoint(err) = err else {
                panic!("a typed refusal");
            };
            assert_eq!(err.code, "env/bad-kdf-params", "{key}={value}");
        }
    }
}
