//! CLI key input, derivation, and lazy legacy fallback.

use std::fs::File;
use std::io::Read;

use super::CliError;
use crate::args::ParsedArgs;
use checkpoint_format::config::StoreConfig;
use checkpoint_format::error::{refusal, CheckpointError};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_integrity::b64::decode_lenient;
use checkpoint_integrity::envelope::{
    key_from_passphrase, key_recipe, legacy_key_recipes, KeyProvider, KeyRecipe, LegacyKeyRule,
    StaticKeyProvider, Zeroizing, DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R,
};

pub const KEY_ID: &str = "checkpoint-env";
pub const KEY_VERSION: i64 = 1;
/// The variable that carries the sealing key.
pub const ENV_KEY_VAR: &str = "CHECKPOINT_ENV_KEY";
/// `1` turns the H125 legacy-key fallback off: only the documented key rule
/// is tried. Unset, empty or `0` leaves it on; any other value refuses.
pub const NO_LEGACY_KEYS_VAR: &str = "CHECKPOINT_NO_LEGACY_KEYS";
const MAX_KEY_FILE_BYTES: u64 = 64 * 1024;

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

/// External key material captured before any init effect. The bytes/string
/// are retained so a successful preflight cannot turn into a later pathname
/// race or mutation-before-key-read failure.
pub(crate) enum KeyInput {
    None,
    File(Zeroizing<Vec<u8>>),
    Environment(String),
}

pub(crate) fn preflight_key_input(flags: &ParsedArgs) -> Result<KeyInput, CliError> {
    if let Some(file) = flags.flag("key-file") {
        return read_key_file(file).map(KeyInput::File);
    }
    Ok(std::env::var(ENV_KEY_VAR)
        .ok()
        .filter(|value| !value.is_empty())
        .map(KeyInput::Environment)
        .unwrap_or(KeyInput::None))
}

fn read_key_file(path: &str) -> Result<Zeroizing<Vec<u8>>, CliError> {
    // Opening a FIFO for reading can block before a byte limit applies.
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?,
        )
    };
    #[cfg(not(unix))]
    let file = checkpoint_fs::wait_limit::bounded(|| File::open(path))?;

    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(refusal(
            "cli/key-file-not-regular",
            "--key-file requires a regular file",
            JsonObject::from([("path", JsonValue::from(path))]),
        )
        .into());
    }
    let too_large = || {
        refusal(
            "cli/key-file-too-large",
            format!("--key-file exceeds the {MAX_KEY_FILE_BYTES}-byte limit"),
            JsonObject::from([
                ("path", JsonValue::from(path)),
                ("limit", JsonValue::Int(MAX_KEY_FILE_BYTES as i64)),
            ]),
        )
    };
    if metadata.len() > MAX_KEY_FILE_BYTES {
        return Err(too_large().into());
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_KEY_FILE_BYTES as usize + 1));
    file.take(MAX_KEY_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
        return Err(too_large().into());
    }
    Ok(bytes)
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
            crate::emit::diagnostic(format_args!(
                "ckpt: warning: sealed values opened only under {}; to migrate, re-seal them with a key the current rule reads the same way (see `ckpt help options`) or pass the key that rule produced as 32 raw bytes in --key-file, then set {NO_LEGACY_KEYS_VAR}=1 so the old reading is no longer accepted",
                candidate.rule.describe()
            ));
        }
    }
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

#[cfg(test)]
mod tests;
