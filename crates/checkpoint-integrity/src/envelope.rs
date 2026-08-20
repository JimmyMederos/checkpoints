//! The open half of `envelope.mjs` — sealed ENV values.
//!
//! Wire format (format-locked): `{key_id, key_version, salt, nonce,
//! ciphertext, tag}`, all base64; key = HKDF-SHA256(master, salt,
//! `checkpoint-engine/env/v1|<captureId>|<scope>|<name>`); AES-256-GCM with
//! a 16-byte tag and AAD = canonical bytes of `{key_id, key_version, label,
//! salt}` where `salt` is the standard-base64 re-encode of the DECODED salt
//! bytes. Ported field-for-field; the primitives live in [`crate::crypto`].
//!
//! Only opening exists here — `verify` never seals. Errors keep the JS
//! classes: [`ErrorKind::Key`] (`CheckpointKeyError`) for every open
//! failure, refusal for provider/length/shape violations, exactly so
//! `openAll`'s batching discrimination (`error instanceof
//! CheckpointKeyError`) reproduces.

use checkpoint_format::error::{key_error, refusal};
use checkpoint_format::{CheckpointError, ErrorKind, JsonObject, JsonValue};

use crate::b64;
use crate::crypto;
use crate::jsval::{field, js_string, js_string_undefined};

const KEY_BYTES: usize = 32;
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;

/// The consumer-supplied key store: `getKey({keyId, keyVersion}) ->
/// Buffer(32) | null` in the JS. `key_version` arrives as the raw envelope
/// value (JS number coercion happens at the provider's discretion — the
/// reference provider compares on `String(version)`).
pub trait KeyProvider {
    fn get_key(
        &self,
        key_id: &JsonValue,
        key_version: &JsonValue,
    ) -> Result<Option<Vec<u8>>, CheckpointError>;
}

/// `staticKeyProvider(keys)`: the reference in-memory provider.
/// `keys` is `(key_id, key_version_string) -> 32 bytes`.
#[derive(Debug, Default)]
pub struct StaticKeyProvider {
    table: Vec<(String, String, Vec<u8>)>,
}

impl StaticKeyProvider {
    pub fn new() -> Self {
        StaticKeyProvider { table: Vec::new() }
    }

    /// Insert `key` under (`key_id`, `String(key_version)`).
    pub fn insert(mut self, key_id: &str, key_version: &str, key: &[u8]) -> Self {
        self.table
            .push((key_id.to_string(), key_version.to_string(), key.to_vec()));
        self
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
            .map(|(_, _, key)| key.clone()))
    }
}

/// The scrypt defaults (`DEFAULT_SCRYPT`).
pub const DEFAULT_SCRYPT_N: u64 = 1 << 15;
pub const DEFAULT_SCRYPT_R: u32 = 8;
pub const DEFAULT_SCRYPT_P: u32 = 1;

/// `keyFromPassphrase(passphrase, salt, {N, r, p})` — stretch typed key
/// material into a real 256-bit key.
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
    Ok(crypto::scrypt(
        passphrase.as_bytes(),
        salt,
        n,
        r,
        p,
        KEY_BYTES,
    ))
}

/// `entryLabel(name, scope, captureId)` — feeds BOTH the HKDF info and the
/// AAD, exactly as the JS routes both bindings through one seam.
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
/// used (the JS `salt.toString("base64")` round-trip).
fn additional_data(
    key_id: &JsonValue,
    key_version: &JsonValue,
    label: &str,
    salt: &[u8],
) -> Option<Vec<u8>> {
    let object = JsonObject::from([
        ("key_id", key_id.clone()),
        ("key_version", key_version.clone()),
        ("label", JsonValue::from(label)),
        ("salt", JsonValue::from(b64::encode_standard(salt))),
    ]);
    // An absent key id/version is JS `undefined`, which the canonical writer
    // REFUSES (`canonical/undefined`); the JS catch in openValue then
    // re-raises it as env/authentication-failed. `None` reproduces that.
    checkpoint_format::canonical_bytes(&JsonValue::Object(object)).ok()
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
    let master = require_key(provider, key_id, key_version, name, scope)?;

    // The whole decode body sits inside the JS try: any structural failure
    // (non-string fields included, which throw TypeError there) is re-raised
    // as env/authentication-failed rather than escaping as a raw error.
    let open = || -> Result<Vec<u8>, CheckpointError> {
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
        let key = crypto::hkdf_sha256(&master, &salt, info.as_bytes(), KEY_BYTES);
        let aad = additional_data(key_id, key_version, &label, &salt).ok_or_else(|| {
            authentication_failed(
                key_id,
                key_version,
                name,
                scope,
                "canonical/undefined: envelope key id/version absent",
            )
        })?;
        let key: [u8; 32] = key.try_into().expect("HKDF length");
        let nonce: [u8; 12] = nonce.try_into().expect("checked above");
        let tag: [u8; 16] = tag.try_into().expect("checked above");
        let ciphertext = b64::decode_lenient(ct_t);
        crypto::gcm256_open(&key, &nonce, &aad, &ciphertext, &tag).ok_or_else(|| {
            authentication_failed(
                key_id,
                key_version,
                name,
                scope,
                // COMPAT: Node's crypto error text is not reproduced (the
                // code and structured detail are what consumers match on).
                "aes-256-gcm authentication failed",
            )
        })
    };
    let opened = open()?;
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
/// A non-key error propagates at once, exactly as the JS.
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
mod tests {
    use super::*;

    fn json(s: &str) -> JsonValue {
        checkpoint_format::parse_json(s).expect("test json")
    }

    #[test]
    fn missing_key_is_key_missing_with_context() {
        let provider = StaticKeyProvider::new();
        let envelope = json(r#"{"key_id":"checkpoint-env","key_version":1}"#);
        let err = open_value(
            &provider,
            &envelope,
            &json(r#""PATH""#),
            &json(r#""process""#),
            Some(&json(r#""cap-1""#)),
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Key);
        assert_eq!(err.code, "env/key-missing");
        assert_eq!(err.message, "key checkpoint-env@v1 is not available");
        assert_eq!(
            field(&JsonValue::Object(err.detail.clone()), "entry"),
            Some(&json(r#""PATH""#))
        );
    }

    #[test]
    fn bad_key_length_refuses() {
        let provider = StaticKeyProvider::new().insert("k", "1", &[0x07; 31]);
        let err = open_value(
            &provider,
            &json(r#"{"key_id":"k","key_version":1}"#),
            &json(r#""N""#),
            &json(r#""S""#),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "env/bad-key-length");
    }

    #[test]
    fn malformed_field_sizes_are_key_errors() {
        let provider = StaticKeyProvider::new().insert("k", "1", &[0x07; 32]);
        // salt/nonce/tag decode to wrong lengths.
        let envelope = json(
            r#"{"key_id":"k","key_version":1,"salt":"Zg==","nonce":"Zg==","tag":"Zg==","ciphertext":"Zg=="}"#,
        );
        let err =
            open_value(&provider, &envelope, &json(r#""N""#), &json(r#""S""#), None).unwrap_err();
        assert_eq!(err.code, "env/envelope-malformed");
        assert_eq!(
            err.message,
            "sealed value for S:N has wrong field sizes (salt 1, nonce 1, tag 1)"
        );
    }

    #[test]
    fn open_all_batches_key_failures() {
        let provider = StaticKeyProvider::new();
        let entries = vec![
            SealedEntry {
                name: json(r#""A""#),
                scope: json(r#""process""#),
                envelope: json(r#"{"key_id":"k","key_version":1}"#),
            },
            SealedEntry {
                name: json(r#""B""#),
                scope: json(r#""shell""#),
                envelope: json(r#"{"key_id":"k","key_version":2}"#),
            },
        ];
        let err = open_all(&provider, &entries, Some(&json(r#""cap""#))).unwrap_err();
        assert_eq!(err.code, "env/unopenable-entries");
        assert_eq!(
            err.message,
            "2 sealed ENV entries are unopenable; restore refused before any write"
        );
        let detail = JsonValue::Object(err.detail.clone());
        let failures = field(&detail, "failures")
            .and_then(JsonValue::as_array)
            .expect("failures");
        assert_eq!(failures.len(), 2);
        assert_eq!(
            field(&failures[0], "code"),
            Some(&JsonValue::from("env/key-missing"))
        );
        let affected = field(&detail, "affected")
            .and_then(JsonValue::as_array)
            .expect("affected");
        assert_eq!(
            affected,
            &[JsonValue::from("process:A"), JsonValue::from("shell:B")]
        );
    }
}
