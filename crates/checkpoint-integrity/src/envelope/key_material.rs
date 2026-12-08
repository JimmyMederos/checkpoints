//! Interpret operator key input and derive bounded master keys.

use super::{Zeroizing, KEY_BYTES};
use crate::{b64, crypto};
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

/// The `maxmem` the passphrase stretch is specified with
/// (`scryptSync(..., {maxmem: 512 MiB})`).
pub const SCRYPT_MAXMEM: u64 = 512 * 1024 * 1024;

/// The most work (`N * r * p`) a derivation may ask for: 2^26, 256 times the
/// defaults (2^15 * 8 * 1). The memory cap alone leaves `p` free, so a
/// crafted store could otherwise ask for hours of CPU (#77).
pub const SCRYPT_MAX_WORK: u128 = 1 << 26;

/// The cost parameters come from `store.json`, which anyone who can write
/// the store controls (H128): range-check them before any derivation, with
/// the limits `scryptSync` applies (OpenSSL's `EVP_PBE_scrypt`), so a
/// crafted store refuses typed `env/bad-kdf-params` instead of panicking or
/// asking for terabytes. `N` > 1 and a power of two; `r`, `p` >= 1;
/// `p * r` < 2^30; `N` < 2^(16 r) when `r` < 16; and the memory
/// `128 r (N + 2) + 128 r p` within [`SCRYPT_MAXMEM`]; and the work
/// `N * r * p` within [`SCRYPT_MAX_WORK`].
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
    } else if n_wide * r_wide * p_wide > SCRYPT_MAX_WORK {
        Some("the derivation's work N * r * p would be over 2^26")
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

#[cfg(test)]
mod work_cap_tests {
    use super::check_scrypt_params;

    #[test]
    fn the_work_cap_admits_exactly_two_to_the_26_and_refuses_one_more() {
        // N 2^15, r 8: p 256 is work 2^26 exactly, inside both caps.
        assert!(check_scrypt_params(1 << 15, 8, 256).is_ok());
        let refused = check_scrypt_params(1 << 15, 8, 257).unwrap_err();
        assert_eq!(refused.code, "env/bad-kdf-params");
        assert!(refused.message.contains("2^26"), "{}", refused.message);
        // The smallest step past the cap that every other guard admits:
        // N 32, r 1 gives work 2^26 at p 2^21 and 2^26 + 32 at one more.
        assert!(check_scrypt_params(32, 1, 1 << 21).is_ok());
        let refused = check_scrypt_params(32, 1, (1 << 21) + 1).unwrap_err();
        assert!(refused.message.contains("2^26"), "{}", refused.message);
    }
}
