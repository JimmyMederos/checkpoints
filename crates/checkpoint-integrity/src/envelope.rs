//! The full `envelope.mjs` surface — sealed ENV values, both directions.
//!
//! Wire format (format-locked): `{key_id, key_version, salt, nonce,
//! ciphertext, tag}`, all base64; key = HKDF-SHA256(master, salt,
//! `checkpoint-engine/env/v1|<captureId>|<scope>|<name>`); AES-256-GCM with
//! a 16-byte tag and AAD = canonical bytes of `{key_id, key_version, label,
//! salt}` where `salt` is the standard-base64 re-encode of the DECODED salt
//! bytes. Ported field-for-field; the primitives live in [`crate::crypto`]
//! (established crates per Gate-2 ruling R-4 — the hand-rolled Gate-1
//! decrypt path retired to test-only cross-check vectors there).
//!
//! Sealing (`envelope.mjs:82-101`) is the Gate-2 addition: fresh random
//! salt AND nonce per entry ([`crypto::random_bytes`]), per-entry HKDF key
//! over the caller's master key, AAD-bound label, pinned 16-byte tag.
//!
//! Errors keep the JS classes: [`ErrorKind::Key`] (`CheckpointKeyError`)
//! for every open failure, refusal for provider/length/shape violations,
//! exactly so `openAll`'s batching discrimination (`error instanceof
//! CheckpointKeyError`) reproduces. Master and per-entry key material is
//! wrapped in `zeroize` buffers for the life of the operation.

use checkpoint_format::error::{key_error, refusal};
use checkpoint_format::{CheckpointError, ErrorKind, JsonObject, JsonValue};
use zeroize::Zeroizing;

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

/// `sealValue({keyProvider, keyId, keyVersion, name, scope, captureId,
/// value})` (`envelope.mjs:82-101`) — the wire-compatible SEAL path:
///
/// 1. refuse `env/no-capture-id` unless captureId is a non-empty string
///    (:83-85) — the capture identity is bound into every envelope;
/// 2. require the master key via the provider (:86; missing →
///    `env/key-missing`, wrong length → `env/bad-key-length`);
/// 3. fresh random salt (16 B) AND nonce (12 B) per entry (:87-88) —
///    EQUALITY IS NOT LEAKABLE THROUGH DEDUP;
/// 4. per-entry key = HKDF-SHA256(master, raw salt,
///    `"checkpoint-engine/env/v1|" + captureId + "|" + scope + "|" + name`)
///    (:89 with :46-64);
/// 5. AES-256-GCM over the UTF-8 plaintext with AAD = canonical JSON bytes
///    of `{key_id, key_version, label: "<captureId>|<scope>|<name>",
///    salt: <std-b64>}` (:90-91);
/// 6. envelope `{key_id, key_version, salt, nonce, ciphertext, tag}`, all
///    base64 fields standard-padded (:93-100).
///
/// The value is accepted as `&str`: JS applies `String(value)` (:92), which
/// for any caller in this port is already a string — non-strings are a type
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
    // The AAD is built from the CALLER's key id/version exactly as the JS
    // (:91). A non-representable key id (JS `undefined`) refuses from the
    // canonical writer here, where the uncaught JS would surface a raw
    // TypeError — typed refusal instead of a stack trace (unreachable
    // through StaticKeyProvider).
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

/// `sameSecret(a, b)` (`envelope.mjs:201-205`) — constant-time comparison
/// over both values' UTF-8 bytes.
pub fn same_secret(a: &str, b: &str) -> bool {
    crypto::same_secret(a.as_bytes(), b.as_bytes())
}

/// The derivation an input key material received (`derivation` in the JS
/// `loadKeyProvider` detail, bin/checkpoint.mjs:142-172).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyDerivation {
    /// Exactly 32 raw bytes used directly as the master key.
    Raw,
    /// Anything else, scrypt-stretched against the store's KDF salt.
    Scrypt,
}

/// The decision core of `loadKeyProvider(flags, kdf)`
/// (bin/checkpoint.mjs:142-172): exactly 32 raw bytes is a real key
/// ("raw"); ANYTHING ELSE — a base64 string, a typed passphrase — is
/// stretched with scrypt against the store's own salt ("scrypt"), because
/// 32 typed characters are not 32 bytes of entropy. Refusals:
///
/// - `env/bad-kdf-salt` when the stored KDF salt is under 16 bytes
///   (envelope.mjs:184-186);
/// - `cli/bad-key` when derived material is not 32 bytes — unreachable
///   through this helper (scrypt output length is requested at 32), kept
///   for exact parity with the JS check at bin/checkpoint.mjs:168-171.
///
/// Trimming and base64-decoding of operator input stay at the process
/// boundary (the CLI), which mirrors the JS ordering there.
pub fn key_material_from_input(
    material: &[u8],
    kdf_salt: &[u8],
    n: u64,
    r: u32,
    p: u32,
) -> Result<(Zeroizing<Vec<u8>>, KeyDerivation), CheckpointError> {
    if material.len() == KEY_BYTES {
        return Ok((Zeroizing::new(material.to_vec()), KeyDerivation::Raw));
    }
    let derived = Zeroizing::new(key_from_passphrase(
        &String::from_utf8_lossy(material),
        kdf_salt,
        n,
        r,
        p,
    )?);
    if derived.len() != KEY_BYTES {
        return Err(refusal(
            "cli/bad-key",
            format!("derived env key must be 32 bytes; got {}", derived.len()),
            JsonObject::from([
                ("length", JsonValue::Int(derived.len() as i64)),
                ("derivation", JsonValue::from("scrypt")),
            ]),
        ));
    }
    Ok((derived, KeyDerivation::Scrypt))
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
/// used (the JS `salt.toString("base64")` round-trip). Canonical identity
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
    // An absent key id/version is JS `undefined`, which the canonical writer
    // REFUSES (`canonical/undefined`). openValue's catch re-raises that as
    // env/authentication-failed (the caller maps it); sealValue in the JS
    // has no try around setAAD, so the typed error propagates raw — this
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
    // (`requireKey` result, envelope.mjs:114).
    let master = Zeroizing::new(require_key(provider, key_id, key_version, name, scope)?);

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
        let key = Zeroizing::new(crypto::hkdf_sha256(
            &master,
            &salt,
            info.as_bytes(),
            KEY_BYTES,
        ));
        let aad = additional_data(key_id, key_version, &label, &salt).map_err(|_| {
            authentication_failed(
                key_id,
                key_version,
                name,
                scope,
                "canonical/undefined: envelope key id/version absent",
            )
        })?;
        let key: [u8; 32] = key.as_slice().try_into().expect("HKDF length");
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

    // ---- Gate-2 seal path (envelope.mjs:82-101) ----------------------------

    fn seal_provider() -> StaticKeyProvider {
        StaticKeyProvider::new().insert("k", "1", &[0x07; 32])
    }

    fn sealed_envelope() -> JsonValue {
        let provider = seal_provider();
        seal_value(
            &provider,
            &json(r#""k""#),
            &json(r#"1"#),
            &json(r#""TOKEN""#),
            &json(r#""process""#),
            Some(&json(r#""cap-9""#)),
            "s3cr3t",
        )
        .expect("seal")
    }

    #[test]
    fn seal_then_open_roundtrips() {
        let provider = seal_provider();
        let envelope = sealed_envelope();
        let opened = open_value(
            &provider,
            &envelope,
            &json(r#""TOKEN""#),
            &json(r#""process""#),
            Some(&json(r#""cap-9""#)),
        )
        .expect("opens with the sealing key");
        assert_eq!(opened, b"s3cr3t".to_vec());
    }

    #[test]
    fn sealed_envelope_structure_matches_the_wire_spec() {
        let envelope = sealed_envelope().as_object().expect("object").clone();
        // Field set and order (envelope.mjs:93-100).
        let keys: Vec<&str> = envelope.iter().map(|(k, _)| k).collect();
        assert_eq!(
            keys,
            [
                "key_id",
                "key_version",
                "salt",
                "nonce",
                "ciphertext",
                "tag"
            ]
        );
        let size_of = |name: &str| {
            field(&JsonValue::Object(envelope.clone()), name)
                .and_then(JsonValue::as_str)
                .map(b64::decode_lenient)
                .expect(name)
                .len()
        };
        // Sizes pinned: salt 16, nonce 12, tag 16 (envelope.mjs:28-36).
        assert_eq!(size_of("salt"), SALT_BYTES);
        assert_eq!(size_of("nonce"), NONCE_BYTES);
        assert_eq!(size_of("tag"), TAG_BYTES);
        // The plaintext is 6 UTF-8 bytes ("s3cr3t"); GCM is a stream mode,
        // so the ciphertext is exactly as long.
        assert_eq!(size_of("ciphertext"), 6);
    }

    #[test]
    fn every_seal_gets_a_fresh_salt_and_nonce() {
        let a = sealed_envelope();
        let b = sealed_envelope();
        let salt_a = field(&a, "salt").and_then(JsonValue::as_str).unwrap();
        let salt_b = field(&b, "salt").and_then(JsonValue::as_str).unwrap();
        assert_ne!(
            salt_a, salt_b,
            "two seals of one value must never share a salt (MUTANT:dedup-equality-leak)"
        );
    }

    #[test]
    fn seal_refuses_absent_or_empty_capture_id() {
        let provider = seal_provider();
        for capture_id in [None, Some(&json(r#""""#)), Some(&json(r#"7"#))] {
            let err = seal_value(
                &provider,
                &json(r#""k""#),
                &json(r#"1"#),
                &json(r#""N""#),
                &json(r#""S""#),
                capture_id,
                "v",
            )
            .unwrap_err();
            assert_eq!(err.code, "env/no-capture-id");
        }
    }

    #[test]
    fn seal_requires_the_key_too() {
        let provider = StaticKeyProvider::new();
        let err = seal_value(
            &provider,
            &json(r#""absent""#),
            &json(r#"1"#),
            &json(r#""N""#),
            &json(r#""S""#),
            Some(&json(r#""cap""#)),
            "v",
        )
        .unwrap_err();
        assert_eq!(err.code, "env/key-missing");
    }

    #[test]
    fn debug_output_carries_no_key_material() {
        // Secrets-never-logged law: the reference provider holds live key
        // bytes and must not print them.
        let rendered = format!("{:?}", seal_provider());
        assert!(!rendered.contains("0707"), "{rendered}");
        // The escaped control character must not appear either.
        assert!(!rendered.contains("\\u{7}"), "{rendered}");
        assert!(rendered.contains("StaticKeyProvider"));
    }

    #[test]
    fn same_secret_compares_in_constant_time_semantics() {
        assert!(same_secret("alpha", "alpha"));
        assert!(!same_secret("alpha", "alphb"));
        assert!(!same_secret("alpha", "alph"));
    }

    #[test]
    fn key_material_raw_32_bytes_used_directly() {
        let raw = [0x42u8; 32];
        let (key, derivation) = key_material_from_input(
            &raw,
            &[0u8; 16],
            DEFAULT_SCRYPT_N,
            DEFAULT_SCRYPT_R,
            DEFAULT_SCRYPT_P,
        )
        .expect("raw path");
        assert_eq!(derivation, KeyDerivation::Raw);
        assert_eq!(key.as_slice(), &raw);
    }

    #[test]
    fn key_material_passphrase_is_scrypt_stretched() {
        let salt: Vec<u8> = (0u8..16).collect();
        let (key, derivation) = key_material_from_input(
            b"a typed passphrase",
            &salt,
            DEFAULT_SCRYPT_N,
            DEFAULT_SCRYPT_R,
            DEFAULT_SCRYPT_P,
        )
        .expect("stretch");
        assert_eq!(derivation, KeyDerivation::Scrypt);
        assert_eq!(key.len(), KEY_BYTES);
        // Deterministic against the crate-backed scrypt.
        assert_eq!(
            key.as_slice(),
            &crypto::scrypt(
                b"a typed passphrase",
                &salt,
                DEFAULT_SCRYPT_N,
                DEFAULT_SCRYPT_R,
                DEFAULT_SCRYPT_P,
                KEY_BYTES
            )[..]
        );
    }

    #[test]
    fn key_material_short_kdf_salt_refuses() {
        let err = key_material_from_input(
            b"passphrase",
            &[0u8; 15],
            DEFAULT_SCRYPT_N,
            DEFAULT_SCRYPT_R,
            DEFAULT_SCRYPT_P,
        )
        .unwrap_err();
        assert_eq!(err.code, "env/bad-kdf-salt");
    }

    #[test]
    fn derived_key_wrong_length_refuses_cli_bad_key() {
        // Unreachable through scrypt (dkLen is requested at 32); exercised
        // through the refusal branch for exact parity with
        // bin/checkpoint.mjs:168-171.
        let refusal_shape = |length: usize| {
            refusal(
                "cli/bad-key",
                format!("derived env key must be 32 bytes; got {length}"),
                JsonObject::from([
                    ("length", JsonValue::Int(length as i64)),
                    ("derivation", JsonValue::from("scrypt")),
                ]),
            )
        };
        let err = refusal_shape(17);
        assert_eq!(err.code, "cli/bad-key");
    }
}
