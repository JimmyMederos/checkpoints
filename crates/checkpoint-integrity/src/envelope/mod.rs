//! The full envelope surface — sealed ENV values, both directions.
//!
//! Wire format: `{key_id, key_version, salt, nonce, ciphertext, tag}`.
//! The byte fields use base64. The key is HKDF-SHA256(master, salt,
//! `checkpoint-engine/env/v1|<captureId>|<scope>|<name>` for legacy labels,
//! or `checkpoint-engine/env/v2|<canonical JSON array>` for labels with a
//! pipe in a component. AES-256-GCM uses a 16-byte tag and AAD is the
//! canonical bytes of `{key_id, key_version, label, salt}`, where `salt` is
//! the standard-base64 re-encode of the DECODED salt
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

mod key_material;
pub use key_material::{
    derive_master_key, key_from_passphrase, key_material_from_input, key_recipe,
    legacy_key_recipes, same_secret, KeyDerivation, KeyRecipe, LegacyKeyRule, SCRYPT_MAXMEM,
};

/// `sealValue({keyProvider, keyId, keyVersion, name, scope, captureId,
/// value})` — the wire-compatible SEAL path:
///
/// 1. refuse `env/no-capture-id` unless captureId is a non-empty string
///    — the capture identity is bound into every envelope;
/// 2. require the master key via the provider (missing →
///    `env/key-missing`, wrong length → `env/bad-key-length`);
/// 3. fresh random salt (16 B) AND nonce (12 B) per entry —
///    EQUALITY IS NOT LEAKABLE THROUGH DEDUP;
/// 4. the per-entry key is HKDF-SHA256(master, raw salt, the versioned label info).
/// 5. AES-256-GCM over the UTF-8 plaintext with AAD = canonical JSON bytes
///    of `{key_id, key_version, label, salt: <std-b64>}`.
/// 6. the envelope contains `{key_id, key_version, salt, nonce, ciphertext, tag}`
///    with standard-padded base64 byte fields. Version 2 adds `label_version: 2`.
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
    let master = require_key(provider, key_id, key_version, name, scope)?;
    let salt = crypto::random_bytes(SALT_BYTES); // MUTANT:dedup-equality-leak
    let nonce = crypto::random_bytes(NONCE_BYTES);
    let fields = entry_label_fields(name, scope, capture_id);
    // Labels with no pipe in any field have exactly two separators. They
    // cannot alias a tuple with a pipe in one of its fields, so those new
    // envelopes can retain the original format for older readers.
    let version = if fields.iter().any(|field| field.contains('|')) {
        LabelVersion::V2
    } else {
        LabelVersion::V1
    };
    let (label, info) = version.encode(fields);
    let mut key = Zeroizing::new([0; KEY_BYTES]);
    crypto::derive_entry_key(&master, &salt, info.as_bytes(), &mut key);
    // The AAD is built from the CALLER's key id/version exactly as given.
    // A non-representable key id (ECMAScript `undefined`) refuses from the
    // canonical writer here — typed refusal instead of a stack trace
    // (unreachable through StaticKeyProvider).
    let aad = additional_data(key_id, key_version, &label, &salt)?;
    let nonce: [u8; NONCE_BYTES] = nonce.try_into().expect("random nonce length");
    let (ciphertext, tag) = crypto::gcm256_seal(&key, &nonce, &aad, value.as_bytes());
    let mut envelope = JsonObject::from([
        ("key_id", key_id.clone()),
        ("key_version", key_version.clone()),
        ("salt", JsonValue::from(b64::encode_standard(&salt))),
        ("nonce", JsonValue::from(b64::encode_standard(&nonce))),
        (
            "ciphertext",
            JsonValue::from(b64::encode_standard(&ciphertext)),
        ),
        ("tag", JsonValue::from(b64::encode_standard(&tag))),
    ]);
    if matches!(version, LabelVersion::V2) {
        envelope.set("label_version", JsonValue::Int(2));
    }
    Ok(envelope.into())
}

fn entry_label_fields(
    name: &JsonValue,
    scope: &JsonValue,
    capture_id: Option<&JsonValue>,
) -> [String; 3] {
    [
        js_string_undefined(capture_id),
        js_string(scope),
        js_string(name),
    ]
}

enum LabelVersion {
    V1,
    V2,
}

impl LabelVersion {
    /// Use one label encoding for both HKDF and AAD. Each version has its
    /// own HKDF domain, so editing or removing the marker also fails AEAD.
    fn encode(&self, fields: [String; 3]) -> (String, String) {
        let (version, label) = match self {
            Self::V1 => (1, fields.join("|")),
            Self::V2 => {
                let tuple = JsonValue::Array(fields.into_iter().map(JsonValue::Str).collect());
                let label = checkpoint_format::canonicalize(&tuple).expect("three JSON strings");
                (2, label)
            }
        };
        let info = format!("checkpoint-engine/env/v{version}|{label}");
        (label, info)
    }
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
) -> Result<Zeroizing<Vec<u8>>, CheckpointError> {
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
    let key = Zeroizing::new(key);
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
    let master = require_key(provider, key_id, key_version, name, scope)?;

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
        let version = match field(envelope, "label_version") {
            // Existing stores may have pipes in a v1 label. Open them with
            // the original derivation, since the old bytes carry no version.
            None => LabelVersion::V1,
            Some(JsonValue::Int(2)) => LabelVersion::V2,
            _ => {
                return Err(authentication_failed(
                    key_id,
                    key_version,
                    name,
                    scope,
                    "unsupported envelope label version",
                ));
            }
        };
        let (label, info) = version.encode(entry_label_fields(name, scope, capture_id));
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
            let mut key = Zeroizing::new([0; KEY_BYTES]);
            crypto::derive_entry_key(master, &salt, info.as_bytes(), &mut key);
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
