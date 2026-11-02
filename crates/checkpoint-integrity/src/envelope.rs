//! The full envelope surface — sealed ENV values, both directions.
//!
//! Wire format (format-locked): `{key_id, key_version, salt, nonce,
//! ciphertext, tag}`, all base64; key = HKDF-SHA256(master, salt,
//! `checkpoint-engine/env/v1|<captureId>|<scope>|<name>`); AES-256-GCM with
//! a 16-byte tag and AAD = canonical bytes of `{key_id, key_version, label,
//! salt}` where `salt` is the standard-base64 re-encode of the DECODED salt
//! bytes. The primitives live in [`crate::crypto`]
//! (established crates; the earlier hand-rolled
//! decrypt path survives only as test-only cross-check vectors there).
//!
//! Sealing uses fresh random
//! salt AND nonce per entry ([`crypto::random_bytes`]), per-entry HKDF key
//! over the caller's master key, AAD-bound label, pinned 16-byte tag.
//!
//! Errors keep their classes: [`ErrorKind::Key`] (`CheckpointKeyError`)
//! for every open failure, refusal for provider/length/shape violations,
//! exactly so `openAll`'s batching discrimination (`error instanceof
//! CheckpointKeyError`) reproduces. Master and per-entry key material is
//! wrapped in `zeroize` buffers for the life of the operation.

use checkpoint_format::error::{key_error, refusal};
use checkpoint_format::{CheckpointError, ErrorKind, JsonObject, JsonValue};
/// Re-exported: key material in this API ([`KeyRecipe`],
/// [`derive_master_key`]) is held in zeroizing buffers, and callers name the
/// type without depending on `zeroize` themselves.
pub use zeroize::Zeroizing;

use crate::b64;
use crate::crypto;
use crate::jsval::{field, js_string, js_string_undefined};

pub(crate) const KEY_BYTES: usize = crypto::KEY_BYTES;
pub(crate) const SALT_BYTES: usize = crypto::SALT_BYTES;
pub(crate) const NONCE_BYTES: usize = crypto::NONCE_BYTES;
pub(crate) const TAG_BYTES: usize = crypto::TAG_BYTES;

// Re-exported so the established public paths (`envelope::DEFAULT_SCRYPT_*`,
// consumed by the CLI) survive the primitive move unchanged.
pub use crate::crypto::{DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R};

/// The consumer-supplied key store: `getKey({keyId, keyVersion}) ->
/// Buffer(32) | null`. `key_version` arrives as the raw envelope
/// value (ECMAScript number coercion happens at the provider's discretion — the
/// reference provider compares on `String(version)`).
pub trait KeyProvider {
    fn get_key(
        &self,
        key_id: &JsonValue,
        key_version: &JsonValue,
    ) -> Result<Option<Vec<u8>>, CheckpointError>;

    /// Another master key for (`key_id`, `key_version`) to try when the key
    /// [`get_key`](Self::get_key) answered fails AEAD authentication on an
    /// envelope: `attempt` counts from 0, and `None` ends the list (at most
    /// [`MAX_FALLBACK_KEYS`] are asked for). The default offers none.
    ///
    /// A candidate is just another key. The envelope is opened with it through
    /// the same HKDF and pinned-tag AES-256-GCM check; nothing is relaxed, and
    /// when no candidate authenticates the open fails exactly as it would
    /// have without them. The CLI uses this for the retired derivations of
    /// the operator's key input (H125), so a provider can derive candidates
    /// lazily: none is asked for unless the first key has already failed.
    fn fallback_key(
        &self,
        _key_id: &JsonValue,
        _key_version: &JsonValue,
        _attempt: usize,
    ) -> Option<Vec<u8>> {
        None
    }

    /// Told that fallback `attempt` (see [`fallback_key`](Self::fallback_key))
    /// opened an envelope the first key could not. The default ignores it.
    fn fallback_opened(&self, _key_id: &JsonValue, _key_version: &JsonValue, _attempt: usize) {}
}

/// The most fallback keys [`open_value`] asks a provider for, per envelope.
pub const MAX_FALLBACK_KEYS: usize = 4;

/// `staticKeyProvider(keys)`: the reference in-memory provider.
/// `keys` is `(key_id, key_version_string) -> 32 bytes`.
///
/// `Debug` is hand-written and REDACTED: a provider holding live key
/// material must never print it (secrets-never-logged law).
#[derive(Default)]
pub struct StaticKeyProvider {
    /// REVISION 6 hardening: held key material zeroizes on drop, not just
    /// the temporary clones inside seal/open.
    table: Vec<(String, String, Zeroizing<Vec<u8>>)>,
}

impl std::fmt::Debug for StaticKeyProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticKeyProvider")
            .field("keys_held", &self.table.len())
            .finish_non_exhaustive()
    }
}

impl StaticKeyProvider {
    pub fn new() -> Self {
        StaticKeyProvider { table: Vec::new() }
    }

    /// Insert `key` under (`key_id`, `String(key_version)`).
    pub fn insert(mut self, key_id: &str, key_version: &str, key: &[u8]) -> Self {
        self.table.push((
            key_id.to_string(),
            key_version.to_string(),
            Zeroizing::new(key.to_vec()),
        ));
        self
    }
}

impl StaticKeyProvider {
    /// Whether a key is held under (`key_id`, `String(key_version)`), without
    /// copying it out.
    pub fn holds(&self, key_id: &JsonValue, key_version: &JsonValue) -> bool {
        let Some(id) = key_id.as_str() else {
            return false;
        };
        let version = js_string(key_version);
        self.table
            .iter()
            .any(|(kid, ver, _)| kid == id && *ver == version)
    }
}

impl KeyProvider for StaticKeyProvider {
    fn get_key(
        &self,
        key_id: &JsonValue,
        key_version: &JsonValue,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        let Some(id) = key_id.as_str() else {
            return Ok(None);
        };
        let version = js_string(key_version);
        Ok(self
            .table
            .iter()
            .find(|(kid, ver, _)| kid == id && *ver == version)
            .map(|(_, _, key)| (**key).clone()))
    }
}

/// The `maxmem` the passphrase stretch is specified with
/// (`scryptSync(..., {maxmem: 512 MiB})`).
pub const SCRYPT_MAXMEM: u64 = 512 * 1024 * 1024;

/// The cost parameters come from `store.json`, which anyone who can write
/// the store controls (H128): range-check them before any derivation, with
/// the limits `scryptSync` applies (OpenSSL's `EVP_PBE_scrypt`), so a
/// crafted store refuses typed `env/bad-kdf-params` instead of panicking or
/// asking for terabytes. `N` > 1 and a power of two; `r`, `p` >= 1;
/// `p * r` < 2^30; `N` < 2^(16 r) when `r` < 16; and the memory
/// `128 r (N + 2) + 128 r p` within [`SCRYPT_MAXMEM`].
fn check_scrypt_params(n: u64, r: u32, p: u32) -> Result<(), CheckpointError> {
    let (n_wide, r_wide, p_wide) = (n as u128, r as u128, p as u128);
    let memory = 128 * r_wide * (n_wide + 2) + 128 * r_wide * p_wide;
    let why = if n <= 1 || !n.is_power_of_two() {
        Some("N must be a power of two greater than 1")
    } else if r == 0 || p == 0 {
        Some("r and p must be at least 1")
    } else if r_wide * p_wide >= 1 << 30 {
        Some("p * r must be under 2^30")
    } else if r < 4 && n >= 1u64 << (16 * r) {
        // From r = 4 on, 2^(16 r) is past every u64 N.
        Some("N must be under 2^(16 r)")
    } else if memory > SCRYPT_MAXMEM as u128 {
        Some("the derivation would need more than the 512 MiB maxmem")
    } else {
        None
    };
    match why {
        None => Ok(()),
        Some(why) => Err(refusal(
            "env/bad-kdf-params",
            format!("the store's key-derivation parameters are out of range: {why}"),
            JsonObject::from([
                ("N", JsonValue::from(n.to_string())),
                ("r", JsonValue::Int(r as i64)),
                ("p", JsonValue::Int(p as i64)),
                ("maxmem", JsonValue::Int(SCRYPT_MAXMEM as i64)),
            ]),
        )),
    }
}

/// `keyFromPassphrase(passphrase, salt, {N, r, p})` — stretch typed key
/// material into a real 256-bit key. Out-of-range cost parameters refuse
/// `env/bad-kdf-params` before any derivation runs.
pub fn key_from_passphrase(
    passphrase: &str,
    salt: &[u8],
    n: u64,
    r: u32,
    p: u32,
) -> Result<Vec<u8>, CheckpointError> {
    if salt.len() < 16 {
        return Err(refusal(
            "env/bad-kdf-salt",
            "passphrase derivation needs a stored random salt of at least 16 bytes",
            JsonObject::from([("salt_bytes", JsonValue::Int(salt.len() as i64))]),
        ));
    }
    check_scrypt_params(n, r, p)?;
    Ok(crypto::scrypt(
        passphrase.as_bytes(),
        salt,
        n,
        r,
        p,
        KEY_BYTES,
    ))
}

/// `sealValue({keyProvider, keyId, keyVersion, name, scope, captureId,
/// value})` — the wire-compatible SEAL path:
///
/// 1. refuse `env/no-capture-id` unless captureId is a non-empty string
///    — the capture identity is bound into every envelope;
/// 2. require the master key via the provider (missing →
///    `env/key-missing`, wrong length → `env/bad-key-length`);
/// 3. fresh random salt (16 B) AND nonce (12 B) per entry —
///    EQUALITY IS NOT LEAKABLE THROUGH DEDUP;
/// 4. per-entry key = HKDF-SHA256(master, raw salt,
///    `"checkpoint-engine/env/v1|" + captureId + "|" + scope + "|" + name`)
/// 5. AES-256-GCM over the UTF-8 plaintext with AAD = canonical JSON bytes
///    of `{key_id, key_version, label: "<captureId>|<scope>|<name>",
///    salt: <std-b64>}`;
/// 6. envelope `{key_id, key_version, salt, nonce, ciphertext, tag}`, all
///    base64 fields standard-padded.
///
/// The value is accepted as `&str`: the sealed value is `String(value)`, which
/// for any caller here is already a string — non-strings are a type
/// error at the call site rather than a runtime coercion.
pub fn seal_value(
    provider: &dyn KeyProvider,
    key_id: &JsonValue,
    key_version: &JsonValue,
    name: &JsonValue,
    scope: &JsonValue,
    capture_id: Option<&JsonValue>,
    value: &str,
) -> Result<JsonValue, CheckpointError> {
    let capture_is_string = capture_id
        .and_then(JsonValue::as_str)
        .is_some_and(|id| !id.is_empty());
    if !capture_is_string {
        return Err(refusal(
            "env/no-capture-id",
            "sealing requires the captureId of the capture this entry belongs to (it is bound into the envelope)",
            JsonObject::from([
                ("entry", name.clone()),
                ("scope", scope.clone()),
            ]),
        ));
    }
    let master = Zeroizing::new(require_key(provider, key_id, key_version, name, scope)?);
    let salt = crypto::random_bytes(SALT_BYTES); // MUTANT:dedup-equality-leak
    let nonce = crypto::random_bytes(NONCE_BYTES);
    let label = entry_label(name, scope, capture_id);
    let info = format!("checkpoint-engine/env/v1|{label}");
    let key = Zeroizing::new(crypto::hkdf_sha256(
        &master,
        &salt,
        info.as_bytes(),
        KEY_BYTES,
    ));
    // The AAD is built from the CALLER's key id/version exactly as given.
    // A non-representable key id (ECMAScript `undefined`) refuses from the
    // canonical writer here — typed refusal instead of a stack trace
    // (unreachable through StaticKeyProvider).
    let aad = additional_data(key_id, key_version, &label, &salt)?;
    let nonce: [u8; NONCE_BYTES] = nonce.try_into().expect("random nonce length");
    let key: [u8; KEY_BYTES] = key.as_slice().try_into().expect("HKDF length");
    let (ciphertext, tag) = crypto::gcm256_seal(&key, &nonce, &aad, value.as_bytes());
    Ok(JsonValue::Object(JsonObject::from([
        ("key_id", key_id.clone()),
        ("key_version", key_version.clone()),
        ("salt", JsonValue::from(b64::encode_standard(&salt))),
        ("nonce", JsonValue::from(b64::encode_standard(&nonce))),
        (
            "ciphertext",
            JsonValue::from(b64::encode_standard(&ciphertext)),
        ),
        ("tag", JsonValue::from(b64::encode_standard(&tag))),
    ])))
}

/// `sameSecret(a, b)` — constant-time comparison
/// over both values' UTF-8 bytes.
pub fn same_secret(a: &str, b: &str) -> bool {
    crypto::same_secret(a.as_bytes(), b.as_bytes())
}

/// The derivation an input key material received (the `derivation` in the
/// key-provider detail).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyDerivation {
    /// Exactly 32 raw bytes used directly as the master key.
    Raw,
    /// Strict canonical base64 text of exactly 32 bytes, decoded and used
    /// directly as the master key.
    Base64,
    /// Anything else, scrypt-stretched against the store's KDF salt.
    Scrypt,
}

impl KeyDerivation {
    /// The name the refusal details and docs use.
    pub fn as_str(self) -> &'static str {
        match self {
            KeyDerivation::Raw => "raw",
            KeyDerivation::Base64 => "base64",
            KeyDerivation::Scrypt => "scrypt",
        }
    }
}

/// How one key input becomes a master key, decided before any scrypt work
/// runs: the key itself, or the passphrase to stretch.
///
/// `Debug` is REDACTED: a recipe holds key material or a passphrase.
#[derive(Clone)]
pub enum KeyRecipe {
    /// These 32 bytes are the master key.
    Raw(Zeroizing<Vec<u8>>),
    /// Stretch this passphrase with scrypt against the store's salt.
    Scrypt(Zeroizing<String>),
}

impl std::fmt::Debug for KeyRecipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            KeyRecipe::Raw(_) => "KeyRecipe::Raw(..)",
            KeyRecipe::Scrypt(_) => "KeyRecipe::Scrypt(..)",
        })
    }
}

impl KeyRecipe {
    /// Whether both recipes give the same master key without deriving it
    /// (constant-time over the material).
    pub fn same_as(&self, other: &KeyRecipe) -> bool {
        match (self, other) {
            (KeyRecipe::Raw(a), KeyRecipe::Raw(b)) => crypto::same_secret(a, b),
            (KeyRecipe::Scrypt(a), KeyRecipe::Scrypt(b)) => {
                crypto::same_secret(a.as_bytes(), b.as_bytes())
            }
            _ => false,
        }
    }
}

/// The text a key input is read as: the bytes as UTF-8 (a byte that is not
/// becomes U+FFFD) with surrounding whitespace, a trailing newline included,
/// trimmed.
fn key_text(input: &[u8]) -> Zeroizing<String> {
    // The lossy conversion copies the input when it is not UTF-8: hold that
    // copy in a zeroizing buffer too.
    let whole = Zeroizing::new(String::from_utf8_lossy(input).into_owned());
    Zeroizing::new(whole.trim().to_string())
}

/// Whether `input` could have been the value of an environment variable as
/// the CLI reads one (valid UTF-8, no NUL): only such input was ever read
/// by the retired environment rule.
fn could_be_environment_value(input: &[u8]) -> bool {
    std::str::from_utf8(input).is_ok() && !input.contains(&0)
}

/// THE store key rule (H125), the same for `--key-file` (the file's bytes)
/// and `CHECKPOINT_ENV_KEY` (the variable's bytes):
///
/// 1. exactly 32 bytes are the key, used as they are ([`KeyDerivation::Raw`]);
/// 2. otherwise the input is read as text and trimmed of surrounding
///    whitespace; text that is strict canonical base64 (standard alphabet,
///    `=` padding, nothing else) of exactly 32 bytes is decoded and those
///    bytes are the key ([`KeyDerivation::Base64`]);
/// 3. anything else is a passphrase, stretched with scrypt against the
///    store's own salt ([`KeyDerivation::Scrypt`]), because typed characters
///    are not key bytes.
///
/// No lenient decoding: a passphrase that merely contains 43 or 44 base64
/// characters among others is a passphrase.
pub fn key_recipe(input: &[u8]) -> (KeyRecipe, KeyDerivation) {
    if input.len() == KEY_BYTES {
        return (
            KeyRecipe::Raw(Zeroizing::new(input.to_vec())),
            KeyDerivation::Raw,
        );
    }
    let text = key_text(input);
    if let Some(bytes) = b64::decode_strict(&text).filter(|bytes| bytes.len() == KEY_BYTES) {
        return (KeyRecipe::Raw(bytes), KeyDerivation::Base64);
    }
    (KeyRecipe::Scrypt(text), KeyDerivation::Scrypt)
}

/// A retired key rule, kept only to open stores sealed under it (H125).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyKeyRule {
    /// The old `CHECKPOINT_ENV_KEY` reading: the trimmed text base64-decoded
    /// LENIENTLY (characters outside the alphabet skipped) and used raw when
    /// that gave 32 bytes, else the text stretched with scrypt. So a
    /// passphrase with 43 or 44 base64 characters was used unstretched, and
    /// a 32-character passphrase was stretched.
    EnvironmentLenientBase64,
    /// The old `--key-file` reading: exactly 32 bytes raw, else the trimmed
    /// text stretched with scrypt. So base64 key text was stretched as a
    /// passphrase instead of decoded.
    KeyFileRawOrScrypt,
}

impl LegacyKeyRule {
    /// What the rule did, in the words of a one-line operator warning.
    pub fn describe(self) -> &'static str {
        match self {
            LegacyKeyRule::EnvironmentLenientBase64 => {
                "the retired CHECKPOINT_ENV_KEY rule (lenient base64: characters outside the alphabet skipped, 32 decoded bytes used raw, everything else stretched)"
            }
            LegacyKeyRule::KeyFileRawOrScrypt => {
                "the retired --key-file rule (only exactly 32 raw bytes used as they are; base64 text stretched with scrypt)"
            }
        }
    }

    fn recipe(self, input: &[u8]) -> KeyRecipe {
        let text = key_text(input);
        match self {
            LegacyKeyRule::EnvironmentLenientBase64 => {
                let decoded = Zeroizing::new(b64::decode_lenient(&text));
                if decoded.len() == KEY_BYTES {
                    KeyRecipe::Raw(decoded)
                } else {
                    KeyRecipe::Scrypt(text)
                }
            }
            LegacyKeyRule::KeyFileRawOrScrypt if input.len() == KEY_BYTES => {
                KeyRecipe::Raw(Zeroizing::new(input.to_vec()))
            }
            LegacyKeyRule::KeyFileRawOrScrypt => KeyRecipe::Scrypt(text),
        }
    }
}

/// The retired readings of `input` that give a DIFFERENT key from
/// [`key_recipe`]'s, each once, in a fixed order: the candidates to try
/// when the documented key fails to authenticate a sealed value. Nothing is
/// derived here. Both readings are offered whichever route the input came
/// by (the same key text may have been sealed through the other route),
/// except that the old environment reading is offered only for input an
/// environment variable could hold (valid UTF-8, no NUL), so a binary key
/// file never gets one. For any input at most one survives (32 bytes differ
/// only under the old environment rule, strict base64 text only under the
/// old file rule, other text only under the old environment rule), so the
/// fallback costs at most one extra scrypt.
pub fn legacy_key_recipes(input: &[u8]) -> Vec<(LegacyKeyRule, KeyRecipe)> {
    let (primary, _) = key_recipe(input);
    let mut out: Vec<(LegacyKeyRule, KeyRecipe)> = Vec::new();
    let rules: &[LegacyKeyRule] = if could_be_environment_value(input) {
        &[
            LegacyKeyRule::EnvironmentLenientBase64,
            LegacyKeyRule::KeyFileRawOrScrypt,
        ]
    } else {
        &[LegacyKeyRule::KeyFileRawOrScrypt]
    };
    for &rule in rules {
        let recipe = rule.recipe(input);
        if !recipe.same_as(&primary) && !out.iter().any(|(_, seen)| seen.same_as(&recipe)) {
            out.push((rule, recipe));
        }
    }
    out
}

/// Turn a recipe into the master key: raw bytes as they are, a passphrase
/// through [`key_from_passphrase`] (salt and cost parameters checked first).
pub fn derive_master_key(
    recipe: &KeyRecipe,
    kdf_salt: &[u8],
    n: u64,
    r: u32,
    p: u32,
) -> Result<Zeroizing<Vec<u8>>, CheckpointError> {
    let (derived, derivation) = match recipe {
        KeyRecipe::Raw(bytes) => (bytes.clone(), "raw"),
        KeyRecipe::Scrypt(text) => (
            Zeroizing::new(key_from_passphrase(text, kdf_salt, n, r, p)?),
            "scrypt",
        ),
    };
    if derived.len() != KEY_BYTES {
        return Err(refusal(
            "cli/bad-key",
            format!("derived env key must be 32 bytes; got {}", derived.len()),
            JsonObject::from([
                ("length", JsonValue::Int(derived.len() as i64)),
                ("derivation", JsonValue::from(derivation)),
            ]),
        ));
    }
    Ok(derived)
}

/// [`key_recipe`] and [`derive_master_key`] in one call, for a caller that
/// has the store's KDF salt and cost parameters in hand. (The CLI calls the
/// two halves itself so it reads `settings.env_key_kdf` only when scrypt
/// runs.) Refusals: `env/bad-kdf-salt` (stored salt under 16 bytes) and
/// `env/bad-kdf-params` when the input is stretched, and `cli/bad-key` when
/// derived material is not 32 bytes (unreachable, kept as a guard).
pub fn key_material_from_input(
    material: &[u8],
    kdf_salt: &[u8],
    n: u64,
    r: u32,
    p: u32,
) -> Result<(Zeroizing<Vec<u8>>, KeyDerivation), CheckpointError> {
    let (recipe, derivation) = key_recipe(material);
    Ok((derive_master_key(&recipe, kdf_salt, n, r, p)?, derivation))
}

/// `entryLabel(name, scope, captureId)` — feeds BOTH the HKDF info and the
/// AAD, so both bindings go through one seam.
fn entry_label(name: &JsonValue, scope: &JsonValue, capture_id: Option<&JsonValue>) -> String {
    format!(
        "{}|{}|{}",
        js_string_undefined(capture_id),
        js_string(scope),
        js_string(name)
    )
}

/// `additionalData(...)`: canonical bytes of `{key_id, key_version, label,
/// salt}`; the salt is re-encoded from the DECODED bytes, so a non-canonical
/// base64 salt field still authenticates against the same AAD the sealer
/// used (a base64 round-trip of the decoded salt). Canonical identity
/// bytes come from checkpoint-format's canonical writer ONLY (UTF-16
/// code-unit key sort; `{key_id, key_version, label, salt}` happens to be
/// alphabetical too — the writer is still the only producer).
fn additional_data(
    key_id: &JsonValue,
    key_version: &JsonValue,
    label: &str,
    salt: &[u8],
) -> Result<Vec<u8>, CheckpointError> {
    let object = JsonObject::from([
        ("key_id", key_id.clone()),
        ("key_version", key_version.clone()),
        ("label", JsonValue::from(label)),
        ("salt", JsonValue::from(b64::encode_standard(salt))),
    ]);
    // An absent key id/version is `undefined`, which the canonical writer
    // REFUSES (`canonical/undefined`). Opening re-raises that as
    // env/authentication-failed (the caller maps it); sealing has no
    // such catch, so the typed error propagates raw — this
    // function propagates it the same way.
    checkpoint_format::canonical_bytes(&JsonValue::Object(object))
}

fn authentication_failed(
    key_id: &JsonValue,
    key_version: &JsonValue,
    name: &JsonValue,
    scope: &JsonValue,
    cause: &str,
) -> CheckpointError {
    key_error(
        "env/authentication-failed",
        format!(
            "sealed value for {}:{} failed authentication (wrong key, rotated key, tampering, or an envelope replayed from another capture)",
            js_string(scope),
            js_string(name)
        ),
        JsonObject::from([
            ("entry", name.clone()),
            ("scope", scope.clone()),
            ("key_id", key_id.clone()),
            ("key_version", key_version.clone()),
            ("cause", JsonValue::from(cause)),
        ]),
    )
}

fn require_key(
    provider: &dyn KeyProvider,
    key_id: &JsonValue,
    key_version: &JsonValue,
    name: &JsonValue,
    scope: &JsonValue,
) -> Result<Vec<u8>, CheckpointError> {
    let key = provider.get_key(key_id, key_version)?;
    let Some(key) = key else {
        return Err(key_error(
            "env/key-missing",
            format!(
                "key {}@v{} is not available",
                js_string(key_id),
                js_string(key_version)
            ),
            JsonObject::from([
                ("key_id", key_id.clone()),
                ("key_version", key_version.clone()),
                ("entry", name.clone()),
                ("scope", scope.clone()),
            ]),
        ));
    };
    if key.len() != KEY_BYTES {
        return Err(refusal(
            "env/bad-key-length",
            format!(
                "key {}@v{} must be {KEY_BYTES} bytes, got {}",
                js_string(key_id),
                js_string(key_version),
                key.len()
            ),
            JsonObject::from([
                ("key_id", key_id.clone()),
                ("key_version", key_version.clone()),
            ]),
        ));
    }
    Ok(key)
}

/// `openValue({keyProvider, envelope, name, scope, captureId})` — one
/// envelope open. Missing key, rotated key, tampering, replay and
/// structural malformation all surface as key errors naming the entry.
pub fn open_value(
    provider: &dyn KeyProvider,
    envelope: &JsonValue,
    name: &JsonValue,
    scope: &JsonValue,
    capture_id: Option<&JsonValue>,
) -> Result<Vec<u8>, CheckpointError> {
    // `envelope?.key_id` / `?.key_version` — absent on a non-object or
    // missing field alike; Null plays `undefined` here (see crate docs).
    let absent = JsonValue::Null;
    let key_id = field(envelope, "key_id").unwrap_or(&absent);
    let key_version = field(envelope, "key_version").unwrap_or(&absent);
    // Master key material lives in a zeroizing buffer for the whole open
    // (`requireKey` result).
    let master = Zeroizing::new(require_key(provider, key_id, key_version, name, scope)?);

    // The whole decode body sits inside one try: any structural failure
    // (non-string fields included) is re-raised
    // as env/authentication-failed rather than escaping as a raw error.
    let open = |master: &[u8]| -> Result<Vec<u8>, CheckpointError> {
        let (Some(salt_t), Some(nonce_t), Some(tag_t), Some(ct_t)) = (
            field(envelope, "salt").and_then(JsonValue::as_str),
            field(envelope, "nonce").and_then(JsonValue::as_str),
            field(envelope, "tag").and_then(JsonValue::as_str),
            field(envelope, "ciphertext").and_then(JsonValue::as_str),
        ) else {
            return Err(authentication_failed(
                key_id,
                key_version,
                name,
                scope,
                "envelope fields are not strings",
            ));
        };
        let salt = b64::decode_lenient(salt_t);
        let nonce = b64::decode_lenient(nonce_t);
        let tag = b64::decode_lenient(tag_t);
        if salt.len() != SALT_BYTES || nonce.len() != NONCE_BYTES || tag.len() != TAG_BYTES {
            return Err(key_error(
                "env/envelope-malformed",
                format!(
                    "sealed value for {}:{} has wrong field sizes (salt {}, nonce {}, tag {})",
                    js_string(scope),
                    js_string(name),
                    salt.len(),
                    nonce.len(),
                    tag.len()
                ),
                JsonObject::from([
                    ("entry", name.clone()),
                    ("scope", scope.clone()),
                    (
                        "expected",
                        JsonValue::Object(JsonObject::from([
                            ("salt", JsonValue::Int(SALT_BYTES as i64)),
                            ("nonce", JsonValue::Int(NONCE_BYTES as i64)),
                            ("tag", JsonValue::Int(TAG_BYTES as i64)),
                        ])),
                    ),
                ]),
            ));
        }
        let label = entry_label(name, scope, capture_id);
        let info = format!("checkpoint-engine/env/v1|{label}");
        let aad = additional_data(key_id, key_version, &label, &salt).map_err(|_| {
            authentication_failed(
                key_id,
                key_version,
                name,
                scope,
                "canonical/undefined: envelope key id/version absent",
            )
        })?;
        let nonce: [u8; 12] = nonce.try_into().expect("checked above");
        let tag: [u8; 16] = tag.try_into().expect("checked above");
        let ciphertext = b64::decode_lenient(ct_t);
        // One AEAD check per candidate master key: the provider's key, then
        // any fallback it offers once that one fails (H125). Each candidate
        // goes through the full HKDF and pinned-tag check; the first that
        // authenticates wins, and none authenticating is the same failure
        // as without fallbacks.
        let try_master = |master: &[u8]| -> Option<Vec<u8>> {
            let key = Zeroizing::new(crypto::hkdf_sha256(
                master,
                &salt,
                info.as_bytes(),
                KEY_BYTES,
            ));
            let key: [u8; 32] = key.as_slice().try_into().expect("HKDF length");
            crypto::gcm256_open(&key, &nonce, &aad, &ciphertext, &tag)
        };
        if let Some(plaintext) = try_master(master) {
            return Ok(plaintext);
        }
        for attempt in 0..MAX_FALLBACK_KEYS {
            let Some(candidate) = provider.fallback_key(key_id, key_version, attempt) else {
                break;
            };
            let candidate = Zeroizing::new(candidate);
            if candidate.len() != KEY_BYTES {
                continue;
            }
            if let Some(plaintext) = try_master(&candidate) {
                provider.fallback_opened(key_id, key_version, attempt);
                return Ok(plaintext);
            }
        }
        Err(authentication_failed(
            key_id,
            key_version,
            name,
            scope,
            // The crypto library's error text is not reproduced (the
            // code and structured detail are what consumers match on).
            "aes-256-gcm authentication failed",
        ))
    };
    let opened = open(&master)?;
    Ok(opened)
}

/// One sealed entry as `verify` collects it from the payload:
/// `{name, scope, envelope}` with raw (possibly hostile) values.
pub struct SealedEntry {
    pub name: JsonValue,
    pub scope: JsonValue,
    pub envelope: JsonValue,
}

/// `openAll(keyProvider, entries, captureId)` — open many; on key failures
/// refuse ONCE listing every affected entry (`env/unopenable-entries`).
/// A non-key error propagates at once.
pub fn open_all(
    provider: &dyn KeyProvider,
    entries: &[SealedEntry],
    capture_id: Option<&JsonValue>,
) -> Result<Vec<JsonValue>, CheckpointError> {
    let mut opened = Vec::new();
    let mut failures = Vec::new();
    for entry in entries {
        match open_value(
            provider,
            &entry.envelope,
            &entry.name,
            &entry.scope,
            capture_id,
        ) {
            Ok(value) => opened.push(JsonValue::Object(JsonObject::from([
                ("name", entry.name.clone()),
                ("scope", entry.scope.clone()),
                // The opened value is text (`Buffer.toString("utf8")`,
                // lossy). Verify counts opens and never surfaces the bytes.
                (
                    "value",
                    JsonValue::from(String::from_utf8_lossy(&value).into_owned()),
                ),
            ]))),
            Err(error) => {
                if error.kind != ErrorKind::Key {
                    return Err(error);
                }
                let detail_key =
                    |key: &str| error.detail.get(key).cloned().unwrap_or(JsonValue::Null);
                failures.push(JsonValue::Object(JsonObject::from([
                    ("name", entry.name.clone()),
                    ("scope", entry.scope.clone()),
                    ("code", JsonValue::from(error.code)),
                    ("key_id", detail_key("key_id")),
                    ("key_version", detail_key("key_version")),
                ])));
            }
        }
    }
    if !failures.is_empty() {
        let affected: Vec<JsonValue> = failures
            .iter()
            .map(|failure| {
                JsonValue::from(format!(
                    "{}:{}",
                    js_string(field(failure, "scope").unwrap_or(&JsonValue::Null)),
                    js_string(field(failure, "name").unwrap_or(&JsonValue::Null))
                ))
            })
            .collect();
        return Err(key_error(
            "env/unopenable-entries",
            format!(
                "{} sealed ENV {} unopenable; restore refused before any write",
                failures.len(),
                if failures.len() == 1 {
                    "entry is"
                } else {
                    "entries are"
                }
            ),
            JsonObject::from([
                ("failures", JsonValue::Array(failures)),
                ("affected", JsonValue::Array(affected)),
            ]),
        ));
    }
    Ok(opened)
}

#[cfg(test)]
mod tests;
