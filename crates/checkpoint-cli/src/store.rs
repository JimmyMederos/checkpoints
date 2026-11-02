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
    key_from_passphrase, key_recipe, legacy_key_recipes, KeyProvider, KeyRecipe, LegacyKeyRule,
    StaticKeyProvider, Zeroizing, DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R,
};

use crate::args::ParsedArgs;
use crate::discover::{self, Origin, Search, StoreLocation};

pub const DEFAULT_STORE_DIR: &str = ".checkpoints";
pub const KEY_ID: &str = "checkpoint-env";
pub const KEY_VERSION: i64 = 1;
/// The variable that carries the sealing key.
pub const ENV_KEY_VAR: &str = "CHECKPOINT_ENV_KEY";
/// `1` turns the H125 legacy-key fallback off: only the documented key rule
/// is tried. Unset, empty or `0` leaves it on; any other value refuses.
pub const NO_LEGACY_KEYS_VAR: &str = "CHECKPOINT_NO_LEGACY_KEYS";

/// Whether the retired key readings may be tried ([`NO_LEGACY_KEYS_VAR`]).
fn legacy_keys_allowed() -> Result<bool, CliError> {
    match std::env::var(NO_LEGACY_KEYS_VAR) {
        Err(_) => Ok(true),
        Ok(raw) => match raw.trim() {
            "" | "0" => Ok(true),
            "1" => Ok(false),
            _ => Err(refusal(
                "cli/usage",
                format!("{NO_LEGACY_KEYS_VAR} takes 1 (no legacy key readings) or 0; got {raw:?}"),
                JsonObject::from([("value", JsonValue::from(raw.as_str()))]),
            )
            .into()),
        },
    }
}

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
    /// The input's bytes: the file's, or the variable's.
    fn bytes(&self) -> Option<&[u8]> {
        match self {
            KeyInput::None => None,
            KeyInput::File(raw) => Some(raw),
            KeyInput::Environment(inline) => Some(inline.as_bytes()),
        }
    }

    pub(crate) fn can_derive_before_init(&self, config: &StoreConfig) -> bool {
        match self.bytes() {
            None => true,
            Some(bytes) if matches!(key_recipe(bytes).0, KeyRecipe::Raw(_)) => true,
            Some(_) => config
                .settings()
                .and_then(|settings| settings.get("env_key_kdf"))
                .and_then(JsonValue::as_object)
                .is_some(),
        }
    }

    /// The key under the ONE documented rule
    /// ([`checkpoint_integrity::envelope::key_recipe`], the same for both
    /// routes), with the input's retired readings held back as lazy
    /// fallbacks (H125) unless [`NO_LEGACY_KEYS_VAR`] turns them off.
    pub(crate) fn derive(&self, config: &StoreConfig) -> Result<Option<EnvKeyProvider>, CliError> {
        self.derive_with(config, legacy_keys_allowed()?)
    }

    fn derive_with(
        &self,
        config: &StoreConfig,
        allow_legacy: bool,
    ) -> Result<Option<EnvKeyProvider>, CliError> {
        let Some(bytes) = self.bytes() else {
            return Ok(None);
        };
        let (recipe, derivation) = key_recipe(bytes);
        let mut scrypt_runs = 0;
        let material = match &recipe {
            KeyRecipe::Raw(key) => key.clone(),
            KeyRecipe::Scrypt(text) => {
                scrypt_runs += 1;
                Zeroizing::new(stretch(text, config)?)
            }
        };
        if material.len() != 32 {
            return Err(refusal(
                "cli/bad-key",
                format!("derived env key must be 32 bytes; got {}", material.len()),
                JsonObject::from([
                    ("length", JsonValue::Int(material.len() as i64)),
                    ("derivation", JsonValue::from(derivation.as_str())),
                ]),
            )
            .into());
        }
        Ok(Some(EnvKeyProvider {
            primary: StaticKeyProvider::new().insert(KEY_ID, &KEY_VERSION.to_string(), &material),
            legacy: legacy_key_recipes(bytes)
                .into_iter()
                .filter(|_| allow_legacy)
                .map(|(rule, recipe)| LegacyKey {
                    rule,
                    recipe,
                    key: std::cell::OnceCell::new(),
                })
                .collect(),
            config: config.clone(),
            scrypt_runs: std::cell::Cell::new(scrypt_runs),
            warned: std::cell::Cell::new(false),
        }))
    }
}

/// One retired reading of the operator's key input, derived only when asked.
struct LegacyKey {
    rule: LegacyKeyRule,
    recipe: KeyRecipe,
    /// `None` inside when the derivation refused (a store without a usable
    /// KDF block): the candidate is then simply absent.
    key: std::cell::OnceCell<Option<Zeroizing<Vec<u8>>>>,
}

/// The CLI's key provider: the key the documented rule derives, under
/// (`checkpoint-env`, `1`), plus the input's retired derivations as
/// fallback candidates (H125).
///
/// The store holds no key verifier, so a key is tested where it is used:
/// [`checkpoint_integrity::envelope::open_value`] asks for a fallback only
/// after this provider's key has failed AEAD authentication on a sealed
/// value. Each retired reading that differs from the documented one (at most
/// one per input) is derived on the first such ask and cached, so a store
/// sealed under the documented rule never pays for a fallback, and a wrong
/// key costs at most one extra scrypt for the whole command. When a fallback
/// opens a value, one warning line goes to stderr naming the retired rule.
/// When none does, the open fails exactly as before: a wrong key is damage.
pub struct EnvKeyProvider {
    primary: StaticKeyProvider,
    legacy: Vec<LegacyKey>,
    config: StoreConfig,
    scrypt_runs: std::cell::Cell<usize>,
    warned: std::cell::Cell<bool>,
}

impl std::fmt::Debug for EnvKeyProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvKeyProvider")
            .field("legacy_candidates", &self.legacy.len())
            .finish_non_exhaustive()
    }
}

impl EnvKeyProvider {
    /// How many scrypt stretches this provider has run: the documented
    /// derivation's (0 or 1) plus every fallback derived so far.
    pub fn scrypt_runs(&self) -> usize {
        self.scrypt_runs.get()
    }

    fn legacy_key(&self, candidate: &LegacyKey) -> Option<Vec<u8>> {
        candidate
            .key
            .get_or_init(|| match &candidate.recipe {
                KeyRecipe::Raw(key) => Some(key.clone()),
                KeyRecipe::Scrypt(text) => {
                    // The cost parameters come from the store, which whoever
                    // can write it controls (H128 bounds memory, not time).
                    // A fallback is never worth more than the documented
                    // cost: past the defaults the candidate is skipped and
                    // the open fails as it would without it.
                    let (salt, n, r, p) = kdf_params(&self.config).ok()?;
                    if n > DEFAULT_SCRYPT_N || r > DEFAULT_SCRYPT_R || p > DEFAULT_SCRYPT_P {
                        return None;
                    }
                    self.scrypt_runs.set(self.scrypt_runs.get() + 1);
                    key_from_passphrase(text, &salt, n, r, p)
                        .ok()
                        .map(Zeroizing::new)
                }
            })
            .as_ref()
            .map(|key| key.to_vec())
    }
}

impl KeyProvider for EnvKeyProvider {
    fn get_key(
        &self,
        key_id: &JsonValue,
        key_version: &JsonValue,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        self.primary.get_key(key_id, key_version)
    }

    fn fallback_key(
        &self,
        key_id: &JsonValue,
        key_version: &JsonValue,
        attempt: usize,
    ) -> Option<Vec<u8>> {
        // Only for the id/version this provider answers at all: an envelope
        // sealed under another key id stays key-missing (cannot tell).
        if !self.primary.holds(key_id, key_version) {
            return None;
        }
        self.legacy_key(self.legacy.get(attempt)?)
    }

    fn fallback_opened(&self, _key_id: &JsonValue, _key_version: &JsonValue, attempt: usize) {
        let Some(candidate) = self.legacy.get(attempt) else {
            return;
        };
        if !self.warned.replace(true) {
            eprintln!(
                "ckpt: warning: sealed values opened only under {}; to migrate, re-seal them with a key the current rule reads the same way (see `ckpt help options`) or pass the key that rule produced as 32 raw bytes in --key-file, then set {NO_LEGACY_KEYS_VAR}=1 so the old reading is no longer accepted",
                candidate.rule.describe()
            );
        }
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

/// `loadKeyProvider(flags, kdf)`: the key from `--key-file` or
/// `CHECKPOINT_ENV_KEY` under the one documented rule (32 raw bytes, else
/// strict base64 of 32 bytes, else scrypt; see
/// [`checkpoint_integrity::envelope::key_recipe`]), with the retired
/// readings as lazy fallbacks ([`EnvKeyProvider`]).
pub fn load_key_provider(
    flags: &ParsedArgs,
    config: &StoreConfig,
) -> Result<Option<EnvKeyProvider>, CliError> {
    preflight_key_input(flags)?.derive(config)
}

/// `keyFromPassphrase(text, Buffer.from(kdf.salt, "base64"), kdf)` — the
/// store's own KDF block supplies salt and cost parameters.
fn stretch(passphrase: &str, config: &StoreConfig) -> Result<Vec<u8>, CliError> {
    let (salt, n, r, p) = kdf_params(config)?;
    Ok(key_from_passphrase(passphrase, &salt, n, r, p)?)
}

/// The store's `settings.env_key_kdf`: salt and cost parameters, typed.
fn kdf_params(config: &StoreConfig) -> Result<(Vec<u8>, u64, u32, u32), CliError> {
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
    Ok((salt, n, r, p))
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

    /// A decoded config whose KDF block is cheap (N = 2^10) so tests can
    /// stretch freely.
    fn cheap_kdf_config() -> StoreConfig {
        kdf_config(1 << 10, 8, 1)
    }

    fn kdf_config(n: i64, r: i64, p: i64) -> StoreConfig {
        let kdf = JsonObject::from([
            ("algorithm", JsonValue::from("scrypt")),
            (
                "salt",
                JsonValue::from(checkpoint_integrity::b64::encode_standard(&[9u8; 16])),
            ),
            ("N", JsonValue::Int(n)),
            ("r", JsonValue::Int(r)),
            ("p", JsonValue::Int(p)),
        ]);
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
        decode_config(&text, "probe").unwrap()
    }

    /// Three values sealed under `master` with the CLI's key id/version.
    fn sealed_under(master: &[u8]) -> Vec<JsonValue> {
        let provider = StaticKeyProvider::new().insert(KEY_ID, "1", master);
        (0..3)
            .map(|i| {
                checkpoint_integrity::envelope::seal_value(
                    &provider,
                    &JsonValue::from(KEY_ID),
                    &JsonValue::Int(KEY_VERSION),
                    &JsonValue::from(format!("NAME_{i}")),
                    &JsonValue::from("process"),
                    Some(&JsonValue::from("cap")),
                    "value",
                )
                .unwrap()
            })
            .collect()
    }

    /// How many of `envelopes` the provider opens.
    fn opens(provider: &EnvKeyProvider, envelopes: &[JsonValue]) -> usize {
        envelopes
            .iter()
            .enumerate()
            .filter(|(i, envelope)| {
                checkpoint_integrity::envelope::open_value(
                    provider,
                    envelope,
                    &JsonValue::from(format!("NAME_{i}")),
                    &JsonValue::from("process"),
                    Some(&JsonValue::from("cap")),
                )
                .is_ok()
            })
            .count()
    }

    /// H125: the retired readings are derived only after the documented key
    /// failed, at most once each per command, and a store sealed under the
    /// documented rule never pays for them.
    #[test]
    fn scrypt_runs_only_for_the_documented_key_and_at_most_once_per_fallback() {
        let config = cheap_kdf_config();
        let stretched = |text: &str| stretch(text, &config).unwrap();
        let key_b64 = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
        let file = |text: &str| {
            KeyInput::File(text.as_bytes().to_vec())
                .derive(&config)
                .unwrap()
                .unwrap()
        };
        let env = |text: &str| {
            KeyInput::Environment(text.to_string())
                .derive(&config)
                .unwrap()
                .unwrap()
        };

        // Base64 text, store sealed under the documented (decoded) key: no
        // scrypt at all, from either route.
        let documented = sealed_under(&[7u8; 32]);
        for provider in [file(&format!("{key_b64}\n")), env(key_b64)] {
            assert_eq!(opens(&provider, &documented), 3);
            assert_eq!(provider.scrypt_runs(), 0);
        }

        // Base64 text, store sealed under the old file rule (the text
        // stretched): one scrypt, for the first value only.
        let old_file = sealed_under(&stretched(key_b64));
        let provider = file(&format!("{key_b64}\n"));
        assert_eq!(opens(&provider, &old_file), 3);
        assert_eq!(provider.scrypt_runs(), 1);

        // A wrong key whose fallback is a stretch: every value fails, the
        // fallback is stretched once for the whole run.
        let wrong = sealed_under(&[8u8; 32]);
        let provider = env(key_b64);
        assert_eq!(opens(&provider, &wrong), 0);
        assert_eq!(provider.scrypt_runs(), 1);

        // A lenient passphrase: the documented key is a stretch (1); the
        // old environment reading is raw and costs nothing more.
        let lenient = "correct horse battery staple, correct horse batter!";
        let old_env = sealed_under(&checkpoint_integrity::b64::decode_lenient(lenient));
        let provider = env(lenient);
        assert_eq!(opens(&provider, &old_env), 3);
        assert_eq!(provider.scrypt_runs(), 1);
        let provider = env(lenient);
        assert_eq!(opens(&provider, &wrong), 0);
        assert_eq!(provider.scrypt_runs(), 1);

        // A passphrase every rule reads the same way has no fallback: one
        // stretch, right key or wrong.
        let plain = sealed_under(&stretched("a typed passphrase"));
        let provider = file("a typed passphrase\n");
        assert_eq!(opens(&provider, &plain), 3);
        assert_eq!(opens(&provider, &wrong), 0);
        assert_eq!(provider.scrypt_runs(), 1);

        // An envelope under another key id is key-missing, never a reason
        // to derive a fallback.
        let other_id = StaticKeyProvider::new().insert("other", "1", &[7u8; 32]);
        let envelope = checkpoint_integrity::envelope::seal_value(
            &other_id,
            &JsonValue::from("other"),
            &JsonValue::Int(1),
            &JsonValue::from("NAME_0"),
            &JsonValue::from("process"),
            Some(&JsonValue::from("cap")),
            "value",
        )
        .unwrap();
        let provider = env(key_b64);
        assert_eq!(opens(&provider, &[envelope]), 0);
        assert_eq!(provider.scrypt_runs(), 0);
    }

    /// Review of H125: a wrong 32-byte binary key file costs no scrypt at all
    /// (the old environment reading is never offered for input no variable
    /// could hold, and the old file reading agrees with the documented one).
    #[test]
    fn a_wrong_binary_key_file_runs_no_scrypt() {
        let config = cheap_kdf_config();
        let mut raw = vec![0xA5u8; 32];
        raw[0] = 0xFF;
        let provider = KeyInput::File(raw)
            .derive_with(&config, true)
            .unwrap()
            .unwrap();
        assert_eq!(opens(&provider, &sealed_under(&[8u8; 32])), 0);
        assert_eq!(provider.scrypt_runs(), 0);

        // A text 32-byte key file still gets the old environment reading
        // (the same text may have been sealed through the variable).
        let provider = KeyInput::File(b"0123456789abcdef0123456789abcdef".to_vec())
            .derive_with(&config, true)
            .unwrap()
            .unwrap();
        assert_eq!(opens(&provider, &sealed_under(&[8u8; 32])), 0);
        assert_eq!(provider.scrypt_runs(), 1);
    }

    /// Review of H125: the store's cost parameters are untrusted; a fallback
    /// stretch never runs above the documented defaults (it is skipped and
    /// the open fails as without it). The documented key is unaffected.
    #[test]
    fn a_fallback_stretch_never_runs_above_the_default_cost() {
        let key_b64 = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
        // Cheap in absolute terms (so this test stays fast even if the cap
        // broke), but p is above the default.
        let costly = kdf_config(1 << 10, 8, 2);
        let old_file = sealed_under(&stretch(key_b64, &costly).unwrap());
        let provider = KeyInput::Environment(key_b64.to_string())
            .derive_with(&costly, true)
            .unwrap()
            .unwrap();
        assert_eq!(opens(&provider, &old_file), 0);
        assert_eq!(provider.scrypt_runs(), 0);
        // At the defaults' bounds the same fallback runs.
        let cheap = cheap_kdf_config();
        let old_file = sealed_under(&stretch(key_b64, &cheap).unwrap());
        let provider = KeyInput::Environment(key_b64.to_string())
            .derive_with(&cheap, true)
            .unwrap()
            .unwrap();
        assert_eq!(opens(&provider, &old_file), 3);
        assert_eq!(provider.scrypt_runs(), 1);
    }

    /// Values under the documented key and under a retired reading open in
    /// one run (candidates are per value, nothing settles on one key), a
    /// tampered value among them still fails, and the fallback is stretched
    /// once. With the fallback turned off only the documented ones open.
    #[test]
    fn mixed_keys_open_per_value_and_tampering_still_fails() {
        let config = cheap_kdf_config();
        let key_b64 = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
        let legacy = sealed_under(&stretch(key_b64, &config).unwrap());
        let documented = sealed_under(&[7u8; 32]);
        let mut tampered = documented[0].clone();
        if let JsonValue::Object(object) = &mut tampered {
            let mut tag = decode_lenient(object.get("tag").and_then(JsonValue::as_str).unwrap());
            tag[0] ^= 1;
            object.set(
                "tag",
                JsonValue::from(checkpoint_integrity::b64::encode_standard(&tag)),
            );
        }
        // NAME_0 tampered (documented key), NAME_1 under the retired reading,
        // NAME_2 under the documented key.
        let order = [&tampered, &legacy[1], &documented[2]];
        let provider = KeyInput::Environment(key_b64.to_string())
            .derive_with(&config, true)
            .unwrap()
            .unwrap();
        let opened: Vec<bool> = order
            .iter()
            .enumerate()
            .map(|(i, envelope)| {
                checkpoint_integrity::envelope::open_value(
                    &provider,
                    envelope,
                    &JsonValue::from(format!("NAME_{i}")),
                    &JsonValue::from("process"),
                    Some(&JsonValue::from("cap")),
                )
                .is_ok()
            })
            .collect();
        assert_eq!(opened, vec![false, true, true]);
        assert_eq!(provider.scrypt_runs(), 1);

        let strict = KeyInput::Environment(key_b64.to_string())
            .derive_with(&config, false)
            .unwrap()
            .unwrap();
        let opened: Vec<bool> = order
            .iter()
            .enumerate()
            .map(|(i, envelope)| {
                checkpoint_integrity::envelope::open_value(
                    &strict,
                    envelope,
                    &JsonValue::from(format!("NAME_{i}")),
                    &JsonValue::from("process"),
                    Some(&JsonValue::from("cap")),
                )
                .is_ok()
            })
            .collect();
        assert_eq!(opened, vec![false, false, true]);
        assert_eq!(strict.scrypt_runs(), 0);
    }
}
