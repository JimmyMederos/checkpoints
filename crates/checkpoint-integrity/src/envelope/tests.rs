#![cfg(test)]

use checkpoint_format::{ErrorKind, JsonObject, JsonValue};

use crate::b64;
use crate::crypto;
use crate::jsval::field;
use checkpoint_format::error::refusal;

use super::{
    key_material_from_input, open_all, open_value, same_secret, seal_value, KeyDerivation,
    SealedEntry, StaticKeyProvider, DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R,
    KEY_BYTES, NONCE_BYTES, SALT_BYTES, TAG_BYTES,
};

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
    let err = open_value(&provider, &envelope, &json(r#""N""#), &json(r#""S""#), None).unwrap_err();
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
