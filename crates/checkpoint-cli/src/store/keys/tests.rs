use super::*;
use checkpoint_format::{decode_config, stamp_config, stringify_json};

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
        KeyInput::File(Zeroizing::new(text.as_bytes().to_vec()))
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
    let provider = KeyInput::File(Zeroizing::new(raw))
        .derive_with(&config, true)
        .unwrap()
        .unwrap();
    assert_eq!(opens(&provider, &sealed_under(&[8u8; 32])), 0);
    assert_eq!(provider.scrypt_runs(), 0);

    // A text 32-byte key file still gets the old environment reading
    // (the same text may have been sealed through the variable).
    let provider = KeyInput::File(Zeroizing::new(b"0123456789abcdef0123456789abcdef".to_vec()))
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
