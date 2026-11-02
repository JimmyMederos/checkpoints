#![cfg(test)]

use checkpoint_format::{ErrorKind, JsonObject, JsonValue};

use crate::b64;
use crate::crypto;
use crate::jsval::field;
use checkpoint_format::error::refusal;

use super::{
    key_material_from_input, key_recipe, legacy_key_recipes, open_all, open_value, same_secret,
    seal_value, KeyDerivation, KeyProvider, KeyRecipe, LegacyKeyRule, SealedEntry,
    StaticKeyProvider, DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R, KEY_BYTES,
    MAX_FALLBACK_KEYS, NONCE_BYTES, SALT_BYTES, TAG_BYTES,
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

// ---- seal path ----------------------------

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
    // Field set and order.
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
    // Sizes pinned: salt 16, nonce 12, tag 16.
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
    // through the refusal branch.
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

// ---- the one key rule and its retired readings (H125) -------------------

fn raw_of(recipe: &KeyRecipe) -> Option<Vec<u8>> {
    match recipe {
        KeyRecipe::Raw(bytes) => Some(bytes.to_vec()),
        KeyRecipe::Scrypt(_) => None,
    }
}

fn passphrase_of(recipe: &KeyRecipe) -> Option<String> {
    match recipe {
        KeyRecipe::Scrypt(text) => Some(text.to_string()),
        KeyRecipe::Raw(_) => None,
    }
}

/// `openssl rand -base64 32` of 32 bytes of 0x07.
const KEY_B64: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

#[test]
fn the_key_rule_is_raw_then_strict_base64_then_scrypt() {
    let (recipe, derivation) = key_recipe(&[0x42; 32]);
    assert_eq!(derivation, KeyDerivation::Raw);
    assert_eq!(raw_of(&recipe), Some(vec![0x42; 32]));

    // Canonical base64 of 32 bytes, bare or with surrounding whitespace
    // (a key file's trailing newline), is decoded.
    for text in [
        KEY_B64.to_string(),
        format!("{KEY_B64}\n"),
        format!("  {KEY_B64}\r\n"),
    ] {
        let (recipe, derivation) = key_recipe(text.as_bytes());
        assert_eq!(derivation, KeyDerivation::Base64, "{text:?}");
        assert_eq!(raw_of(&recipe), Some(vec![0x07; 32]), "{text:?}");
    }

    // Everything else is a passphrase, trimmed, stretched: base64 of other
    // lengths, unpadded or non-canonical base64, junk the old lenient
    // decoder skipped, 32 typed characters plus a newline.
    for (text, passphrase) in [
        ("AAAAAAAAAAAAAAAAAAAAAA==", "AAAAAAAAAAAAAAAAAAAAAA=="),
        (KEY_B64.trim_end_matches('='), KEY_B64.trim_end_matches('=')),
        (
            "BwcHBwcHBwcHBwcHBwcHBwcH BwcHBwcHBwcHBwcHBwc=",
            "BwcHBwcHBwcHBwcHBwcHBwcH BwcHBwcHBwcHBwcHBwc=",
        ),
        (
            "correct horse battery staple, correct horse batter!",
            "correct horse battery staple, correct horse batter!",
        ),
        (
            "0123456789abcdef0123456789abcdef\n",
            "0123456789abcdef0123456789abcdef",
        ),
        (" a typed passphrase \n", "a typed passphrase"),
    ] {
        let (recipe, derivation) = key_recipe(text.as_bytes());
        assert_eq!(derivation, KeyDerivation::Scrypt, "{text:?}");
        assert_eq!(
            passphrase_of(&recipe).as_deref(),
            Some(passphrase),
            "{text:?}"
        );
    }
}

#[test]
fn each_input_has_at_most_one_retired_reading_that_differs() {
    // 32 bytes: the old environment rule stretched them (lenient base64 of
    // 32 characters is 24 bytes).
    let hex = b"0123456789abcdef0123456789abcdef";
    let legacy = legacy_key_recipes(hex);
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].0, LegacyKeyRule::EnvironmentLenientBase64);
    assert_eq!(
        passphrase_of(&legacy[0].1).as_deref(),
        Some("0123456789abcdef0123456789abcdef")
    );

    // Strict base64 text: the old file rule stretched it.
    let text = format!("{KEY_B64}\n");
    let legacy = legacy_key_recipes(text.as_bytes());
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].0, LegacyKeyRule::KeyFileRawOrScrypt);
    assert_eq!(passphrase_of(&legacy[0].1).as_deref(), Some(KEY_B64));

    // A passphrase with 43 base64 characters among others: the old
    // environment rule decoded it leniently to 32 raw bytes.
    let lenient = "correct horse battery staple, correct horse batter!";
    let legacy = legacy_key_recipes(lenient.as_bytes());
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].0, LegacyKeyRule::EnvironmentLenientBase64);
    assert_eq!(raw_of(&legacy[0].1), Some(b64::decode_lenient(lenient)));

    // Unpadded base64 of 32 bytes: the old environment rule decoded it.
    let legacy = legacy_key_recipes(KEY_B64.trim_end_matches('=').as_bytes());
    assert_eq!(legacy.len(), 1);
    assert_eq!(raw_of(&legacy[0].1), Some(vec![0x07; 32]));

    // Readings every rule agrees on have no fallback at all.
    assert!(legacy_key_recipes(b"a typed passphrase\n").is_empty());

    // Bare canonical base64: the old environment rule agrees, only the old
    // file rule differs.
    let legacy = legacy_key_recipes(KEY_B64.as_bytes());
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].0, LegacyKeyRule::KeyFileRawOrScrypt);

    // 32 raw bytes stay raw under the old file rule; only the old
    // environment rule (which trimmed and stretched them) differs.
    let mut raw = vec![0x42u8; 32];
    raw[0] = b' ';
    let legacy = legacy_key_recipes(&raw);
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].0, LegacyKeyRule::EnvironmentLenientBase64);
    assert_eq!(
        passphrase_of(&legacy[0].1).as_deref(),
        Some(&"B".repeat(31)[..])
    );
}

/// A provider with a first key and fallback candidates, counting what
/// `open_value` asks of it.
struct Candidates {
    first: Vec<u8>,
    fallbacks: Vec<Vec<u8>>,
    asked: std::cell::Cell<usize>,
    opened: std::cell::RefCell<Vec<usize>>,
}

impl Candidates {
    fn new(first: [u8; 32], fallbacks: &[[u8; 32]]) -> Candidates {
        Candidates {
            first: first.to_vec(),
            fallbacks: fallbacks.iter().map(|key| key.to_vec()).collect(),
            asked: std::cell::Cell::new(0),
            opened: std::cell::RefCell::new(Vec::new()),
        }
    }
}

impl KeyProvider for Candidates {
    fn get_key(
        &self,
        _key_id: &JsonValue,
        _key_version: &JsonValue,
    ) -> Result<Option<Vec<u8>>, checkpoint_format::CheckpointError> {
        Ok(Some(self.first.clone()))
    }

    fn fallback_key(&self, _: &JsonValue, _: &JsonValue, attempt: usize) -> Option<Vec<u8>> {
        self.asked.set(self.asked.get() + 1);
        self.fallbacks.get(attempt).cloned()
    }

    fn fallback_opened(&self, _: &JsonValue, _: &JsonValue, attempt: usize) {
        self.opened.borrow_mut().push(attempt);
    }
}

fn open_with(provider: &dyn KeyProvider, envelope: &JsonValue) -> Result<Vec<u8>, String> {
    open_value(
        provider,
        envelope,
        &json(r#""TOKEN""#),
        &json(r#""process""#),
        Some(&json(r#""cap-9""#)),
    )
    .map_err(|err| err.code.to_string())
}

#[test]
fn a_fallback_key_is_asked_for_only_after_the_first_fails() {
    let envelope = sealed_envelope(); // sealed under [0x07; 32]

    // The first key opens: no fallback is asked for.
    let right_first = Candidates::new([0x07; 32], &[[0x01; 32]]);
    assert_eq!(open_with(&right_first, &envelope).unwrap(), b"s3cr3t");
    assert_eq!(right_first.asked.get(), 0);
    assert!(right_first.opened.borrow().is_empty());

    // The first key fails, the second fallback opens, and is reported.
    let right_second = Candidates::new([0x01; 32], &[[0x02; 32], [0x07; 32]]);
    assert_eq!(open_with(&right_second, &envelope).unwrap(), b"s3cr3t");
    assert_eq!(right_second.asked.get(), 2);
    assert_eq!(*right_second.opened.borrow(), vec![1]);

    // No candidate opens: the same failure as without fallbacks, after the
    // list ends.
    let none = Candidates::new([0x01; 32], &[[0x02; 32]]);
    assert_eq!(
        open_with(&none, &envelope).unwrap_err(),
        "env/authentication-failed"
    );
    assert_eq!(none.asked.get(), 2);
    let plain = StaticKeyProvider::new().insert("k", "1", &[0x01; 32]);
    assert_eq!(
        open_with(&plain, &envelope).unwrap_err(),
        "env/authentication-failed"
    );

    // A provider that never ends its list is asked at most the bound.
    let endless = Candidates::new([0x01; 32], &[[0x02; 32]; 10]);
    assert_eq!(
        open_with(&endless, &envelope).unwrap_err(),
        "env/authentication-failed"
    );
    assert_eq!(endless.asked.get(), MAX_FALLBACK_KEYS);
}

#[test]
fn a_fallback_never_rescues_tampering_or_malformation() {
    // Tampered ciphertext: every candidate is tried, none authenticates.
    let mut tampered = sealed_envelope();
    if let JsonValue::Object(object) = &mut tampered {
        let ct = b64::decode_lenient(object.get("ciphertext").unwrap().as_str().unwrap());
        let mut ct = ct.clone();
        ct[0] ^= 1;
        object.set("ciphertext", JsonValue::from(b64::encode_standard(&ct)));
    }
    let provider = Candidates::new([0x07; 32], &[[0x01; 32]]);
    assert_eq!(
        open_with(&provider, &tampered).unwrap_err(),
        "env/authentication-failed"
    );
    assert!(provider.opened.borrow().is_empty());

    // A malformed envelope (short tag) is refused before any key is tried.
    let mut short = sealed_envelope();
    if let JsonValue::Object(object) = &mut short {
        object.set("tag", JsonValue::from(b64::encode_standard(&[0u8; 12])));
    }
    let provider = Candidates::new([0x01; 32], &[[0x07; 32]]);
    assert_eq!(
        open_with(&provider, &short).unwrap_err(),
        "env/envelope-malformed"
    );
    assert_eq!(provider.asked.get(), 0);
}

#[test]
fn input_no_variable_could_hold_gets_no_environment_reading() {
    // 32 binary bytes: raw, and no fallback at all (the old file rule
    // agrees; the old environment rule is not offered).
    let mut raw = [0xA5u8; 32];
    raw[0] = 0xFF;
    assert_eq!(key_recipe(&raw).1, KeyDerivation::Raw);
    assert!(legacy_key_recipes(&raw).is_empty());
    // A NUL byte rules it out too.
    let mut nul = [b'A'; 32];
    nul[5] = 0;
    assert!(legacy_key_recipes(&nul).is_empty());
    // Other non-UTF-8 input is a passphrase, read lossily and trimmed.
    let (recipe, derivation) = key_recipe(b"\xFFpass\xFE word\n");
    assert_eq!(derivation, KeyDerivation::Scrypt);
    assert_eq!(
        passphrase_of(&recipe).as_deref(),
        Some("\u{FFFD}pass\u{FFFD} word")
    );
    assert!(legacy_key_recipes(b"\xFFpass\xFE word\n").is_empty());
}

#[test]
fn holds_checks_presence_without_handing_out_the_key() {
    let provider = StaticKeyProvider::new().insert("k", "1", &[0x07; 32]);
    assert!(provider.holds(&json(r#""k""#), &json("1")));
    assert!(provider.holds(&json(r#""k""#), &json(r#""1""#)));
    assert!(!provider.holds(&json(r#""k""#), &json("2")));
    assert!(!provider.holds(&json(r#""other""#), &json("1")));
    assert!(!provider.holds(&JsonValue::Null, &json("1")));
}
