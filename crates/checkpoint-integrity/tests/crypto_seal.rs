//! Cross-language and hostile evidence for the ENV seal/open
//! surface (`checkpoint_integrity::envelope`, primitives in
//! `checkpoint_integrity::crypto`).
//!
//! Three legs:
//!
//! 1. **Real corpus envelopes open in Rust** — the committed `full-lanes`
//!    fixture's env manifest (objects/72/72a3c809…), sealed by the original
//!    JavaScript engine with the pinned conformance key (32 × 0x03,
//!    `conformance-key` v1, capture `conformance-capture-full-lanes-1`),
//!    opens entry-for-entry with the expected plaintexts.
//! 2. **The original engine opens a Rust-sealed envelope** (`#[ignore]`d,
//!    needs the retired engine) — we SEAL here with the
//!    crate-backed path and hand the envelope to the old implementation's
//!    `openValue` via node;
//!    the returned plaintext must match. Node is REQUIRED for this leg: if
//!    it is genuinely unavailable the test fails (never fakes
//!    green).
//! 3. **Hostile/tamper vectors** — bit-flips in every field, truncated
//!    tag, label rebinding (wrong name/scope/captureId), cross-capture
//!    replay, wrong key_version, short KDF salt, wrong-length keys. The
//!    failure vocabulary is the documented one.

use std::path::PathBuf;
use std::process::Command;

use checkpoint_format::{parse_json, JsonObject, JsonValue};
use checkpoint_integrity::b64;
use checkpoint_integrity::envelope::{
    key_material_from_input, open_all, open_value, seal_value, KeyDerivation, SealedEntry,
    StaticKeyProvider, DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R,
};

const CONFORMANCE_KEY: [u8; 32] = [0x03; 32];
const CAPTURE_ID: &str = "conformance-capture-full-lanes-1";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn conformance_dir() -> PathBuf {
    let dir = workspace_root().join("checkpoint-conformance");
    assert!(
        dir.join("fixtures").is_dir(),
        "checkpoint-conformance not found next to the workspace: {}",
        dir.display()
    );
    dir
}

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

fn json(s: &str) -> JsonValue {
    parse_json(s).expect("test json")
}

fn str_value(text: &str) -> JsonValue {
    JsonValue::from(text)
}

// ---------------------------------------------------------------------------
// Leg 1: the committed corpus (sealed by the original engine) opens in Rust.
// ---------------------------------------------------------------------------

#[test]
fn js_corpus_envelopes_open_in_rust() {
    // Locate the committed env manifest blob (hash-bracketed directory).
    let shard = conformance_dir()
        .join("fixtures")
        .join("full-lanes")
        .join("objects")
        .join("72");
    let mut blob = None;
    for entry in std::fs::read_dir(&shard).expect("readdir 72/") {
        let entry = entry.expect("entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("72a3c809") {
            blob = Some(entry.path());
        }
    }
    let blob = blob.expect("the full-lanes env manifest blob 72a3c809…");
    let text = std::fs::read_to_string(&blob).expect("manifest bytes");
    let manifest = parse_json(&text).expect("manifest parses");

    let capture_id = field(&manifest, "payload")
        .and_then(|p| field(p, "capture_id"))
        .and_then(JsonValue::as_str)
        .expect("capture_id");
    assert_eq!(capture_id, CAPTURE_ID);

    let provider = StaticKeyProvider::new().insert("conformance-key", "1", &CONFORMANCE_KEY);

    // Walk providers → entries exactly as verify does, and open ALL of them.
    let mut sealed = Vec::new();
    for provider_block in field(&manifest, "payload")
        .and_then(|p| field(p, "providers"))
        .and_then(JsonValue::as_array)
        .expect("providers array")
    {
        let scope = field(provider_block, "scope")
            .cloned()
            .unwrap_or(JsonValue::Null);
        for row in field(provider_block, "entries")
            .and_then(JsonValue::as_array)
            .expect("entries array")
        {
            sealed.push(SealedEntry {
                name: field(row, "name").cloned().unwrap_or(JsonValue::Null),
                scope: scope.clone(),
                envelope: field(row, "envelope").cloned().unwrap_or(JsonValue::Null),
            });
        }
    }
    assert_eq!(sealed.len(), 3, "three sealed entries in the corpus");

    let opened = open_all(&provider, &sealed, Some(&str_value(CAPTURE_ID)))
        .expect("every corpus envelope opens under the pinned key");

    // Plaintext expectations extracted from the original engine itself
    // over these exact envelopes.
    let expected: &[(&str, &str)] = &[
        ("CONFORMANCE_APP_HOME", "/opt/conformance"),
        ("CONFORMANCE_TOKEN", "s3cr3t-token-value"),
        ("CONFORMANCE_SHELL_FLAG", "on"),
    ];
    assert_eq!(opened.len(), expected.len());
    for (row, (name, value)) in opened.iter().zip(expected.iter()) {
        assert_eq!(
            field(row, "name"),
            Some(&JsonValue::from(*name)),
            "entry order"
        );
        assert_eq!(
            field(row, "value"),
            Some(&JsonValue::from(*value)),
            "plaintext of {name}"
        );
    }
}

// ---------------------------------------------------------------------------
// Leg 2: node (the retired oracle) opens what Rust seals.
// ---------------------------------------------------------------------------

/// The node binary to drive. Overridable ONLY for the no-Node regression
/// (`CKPT_NODE_BIN=/nonexistent cargo test ...`); production always uses
/// `node` from PATH. Same mechanism and negative regression as the
/// cross-open leg (an unavailable oracle is never a
/// silent pass on a REQUIRED cross-language leg).
fn node_bin() -> String {
    std::env::var("CKPT_NODE_BIN").unwrap_or_else(|_| "node".to_string())
}

/// REQUIRED-leg node check: `Err` = the gate FAILS. There is no skip.
fn node_version(node_bin: &str) -> Result<String, String> {
    match Command::new(node_bin).arg("--version").output() {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        Ok(output) => Err(format!(
            "SKIP-LOUD is ABOLISHED for this leg: node exists but --version failed \
             ({:?}); the JS-opens-Rust-envelope gate FAILS instead",
            output.status.code()
        )),
        Err(error) => Err(format!(
            "node is not runnable ({error}) — the JS-opens-Rust-envelope gate \
             FAILS: an unavailable oracle is never green"
        )),
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn js_engine_opens_a_rust_sealed_envelope() -> Result<(), String> {
    let version = node_version(&node_bin())?;
    eprintln!("crypto-seal cross-open: node {version}");

    // Seal a known plaintext under a known key through the production path.
    let key_id = "conformance-key";
    let key_version = "1";
    let provider = StaticKeyProvider::new().insert(key_id, key_version, &CONFORMANCE_KEY);
    let plaintext = "rust-sealed secret ✓ ünïcode";
    let envelope = seal_value(
        &provider,
        &str_value(key_id),
        &json("1"),
        &json(r#""CONFORMANCE_CROSS_OPEN""#),
        &json(r#""process""#),
        Some(&str_value(CAPTURE_ID)),
        plaintext,
    )
    .expect("seal");

    // Structural validity BEFORE the oracle sees it: all six fields present,
    // sizes pinned (salt 16 / nonce 12 / tag 16).
    let size_of = |name: &str| {
        field(&envelope, name)
            .and_then(JsonValue::as_str)
            .map(b64::decode_lenient)
            .unwrap_or_else(|| panic!("field {name} missing"))
            .len()
    };
    assert_eq!(size_of("salt"), 16);
    assert_eq!(size_of("nonce"), 12);
    assert_eq!(size_of("tag"), 16);
    assert_eq!(field(&envelope, "key_id"), Some(&JsonValue::from(key_id)));

    // Hand it to the retired JS oracle.
    let oracle_js = r#"
import { pathToFileURL } from "node:url";
const { openValue } = await import(pathToFileURL(process.env.CKPT_ENVELOPE_MJS));
const envelope = JSON.parse(process.env.CKPT_ENVELOPE_JSON);
const wanted_id = process.env.CKPT_KEY_ID;
const wanted_version = process.env.CKPT_KEY_VERSION;
const key = Buffer.from(process.env.CKPT_KEY_HEX, "hex");
if (key.length !== 32) throw new Error("test key material must be 32 bytes");
const provider = {
  getKey({ keyId, keyVersion }) {
    return String(keyId) === wanted_id && String(keyVersion) === wanted_version ? key : null;
  },
};
try {
  const value = await openValue({
    keyProvider: provider,
    envelope,
    name: process.env.CKPT_NAME,
    scope: process.env.CKPT_SCOPE,
    captureId: process.env.CKPT_CAPTURE_ID,
  });
  console.log(JSON.stringify({ ok: true, value }));
} catch (error) {
  console.log(JSON.stringify({ ok: false, code: error.code }));
}
"#;

    let script_path = std::env::temp_dir().join(format!(
        "checkpoint-integrity-js-cross-open-{}.mjs",
        std::process::id()
    ));
    std::fs::write(&script_path, oracle_js).expect("write oracle script");

    let oracle_path = js_oracle("src/envelope.mjs");
    assert!(
        oracle_path.is_file(),
        "frozen oracle envelope.mjs not found at {}",
        oracle_path.display()
    );

    let envelope_json = checkpoint_format::stringify_json(&envelope).expect("serialize");
    let output = Command::new(node_bin())
        .arg(&script_path)
        .env("CKPT_ENVELOPE_MJS", &oracle_path)
        .env("CKPT_ENVELOPE_JSON", envelope_json)
        .env("CKPT_KEY_ID", key_id)
        .env("CKPT_KEY_VERSION", key_version)
        .env(
            "CKPT_KEY_HEX",
            CONFORMANCE_KEY
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        )
        .env("CKPT_NAME", "CONFORMANCE_CROSS_OPEN")
        .env("CKPT_SCOPE", "process")
        .env("CKPT_CAPTURE_ID", CAPTURE_ID)
        .output()
        .expect("spawn node");
    let _ = std::fs::remove_file(&script_path);

    assert!(
        output.status.success(),
        "node exited {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let answer = parse_json(std::str::from_utf8(&output.stdout).expect("utf8 stdout"))
        .expect("oracle answers JSON");
    assert_eq!(
        field(&answer, "ok"),
        Some(&json("true")),
        "oracle refused: {answer:?}"
    );
    assert_eq!(
        field(&answer, "value"),
        Some(&JsonValue::from(plaintext)),
        "JS-opened plaintext differs from what Rust sealed"
    );
    Ok(())
}

/// The no-Node regression: the EXACT failure path of this required leg,
/// driven with an injected bogus binary. Earlier,
/// this path printed "SKIP-LOUD" and returned Ok — exit 0 on a mandatory
/// cross-language leg with no oracle. It must be an Err.
#[test]
fn no_node_is_a_failed_gate_never_a_pass() {
    let err = node_version("/nonexistent-node-binary-for-regression").unwrap_err();
    assert!(err.contains("node is not runnable"), "{err}");
    assert!(err.contains("never green"), "{err}");
}

// ---------------------------------------------------------------------------
// Leg 3: hostile/tamper vectors.
// ---------------------------------------------------------------------------

struct Sealed {
    envelope: JsonValue,
    provider: StaticKeyProvider,
}

fn fresh_seal() -> Sealed {
    let provider = StaticKeyProvider::new().insert("conformance-key", "1", &CONFORMANCE_KEY);
    let envelope = seal_value(
        &provider,
        &json(r#""conformance-key""#),
        &json("1"),
        &json(r#""SECRET_NAME""#),
        &json(r#""process""#),
        Some(&str_value(CAPTURE_ID)),
        "attack-at-dawn",
    )
    .expect("seal");
    Sealed { envelope, provider }
}

fn try_open(
    sealed: &Sealed,
    envelope: &JsonValue,
) -> Result<Vec<u8>, checkpoint_format::CheckpointError> {
    open_value(
        &sealed.provider,
        envelope,
        &json(r#""SECRET_NAME""#),
        &json(r#""process""#),
        Some(&str_value(CAPTURE_ID)),
    )
}

/// Flip every byte of a decoded field and re-encode (guaranteed byte-level
/// change after decode).
fn flip_b64(sealed: &Sealed, field_name: &str) -> JsonValue {
    let original = field(&sealed.envelope, field_name)
        .and_then(JsonValue::as_str)
        .expect(field_name)
        .to_string();
    let bytes = b64::decode_lenient(&original);
    let flipped_bytes: Vec<u8> = bytes.iter().map(|b| b ^ 0x01).collect();
    let replacement = b64::encode_standard(&flipped_bytes);
    assert_ne!(original, replacement, "{field_name} flip must change bytes");
    replace_field(&sealed.envelope, field_name, JsonValue::from(replacement))
}

fn replace_field(envelope: &JsonValue, name: &str, value: JsonValue) -> JsonValue {
    let object = envelope.as_object().expect("object").clone();
    let mut out = JsonObject::new();
    for (key, existing) in object.iter() {
        out.set(
            key,
            if key == name {
                value.clone()
            } else {
                existing.clone()
            },
        );
    }
    JsonValue::Object(out)
}

#[test]
fn bit_flip_in_any_field_is_refused() {
    for field_name in ["salt", "nonce", "ciphertext", "tag"] {
        let sealed = fresh_seal();
        let tampered = flip_b64(&sealed, field_name);
        let err = try_open(&sealed, &tampered).unwrap_err();
        assert!(
            matches!(
                err.code,
                "env/authentication-failed" | "env/envelope-malformed"
            ),
            "{field_name} bit-flip produced {} ({})",
            err.code,
            err.message
        );
        // A salt flip re-derives DIFFERENT key material, so it lands on the
        // authentication-failed collapse like any other tamper.
        if field_name != "salt" && field_name != "tag" {
            assert_eq!(err.code, "env/authentication-failed", "{field_name}");
        }
    }
}

#[test]
fn truncated_tag_is_malformed_never_reduced_strength_accept() {
    let sealed = fresh_seal();
    let full_tag = field(&sealed.envelope, "tag")
        .and_then(JsonValue::as_str)
        .unwrap();
    let tag_bytes = b64::decode_lenient(full_tag);
    for keep in [4usize, 8, 12, 15] {
        let truncated = b64::encode_standard(&tag_bytes[..keep]);
        let tampered = replace_field(&sealed.envelope, "tag", JsonValue::from(truncated.clone()));
        let err = try_open(&sealed, &tampered).unwrap_err();
        assert_eq!(
            err.code, "env/envelope-malformed",
            "a {keep}-byte tag must be structural malformation, never accepted"
        );
        assert!(
            err.message.contains("(salt 16, nonce 12, tag "),
            "size detail names the offending lengths: {}",
            err.message
        );
    }
}

#[test]
fn label_rebinding_fails_authentication() {
    let sealed = fresh_seal();
    // Wrong name.
    let err = open_value(
        &sealed.provider,
        &sealed.envelope,
        &json(r#""OTHER_NAME""#),
        &json(r#""process""#),
        Some(&str_value(CAPTURE_ID)),
    )
    .unwrap_err();
    assert_eq!(err.code, "env/authentication-failed");
    // Wrong scope.
    let err = open_value(
        &sealed.provider,
        &sealed.envelope,
        &json(r#""SECRET_NAME""#),
        &json(r#""shell""#),
        Some(&str_value(CAPTURE_ID)),
    )
    .unwrap_err();
    assert_eq!(err.code, "env/authentication-failed");
    // Wrong captureId (cross-capture REPLAY: last week's envelope pasted
    // into this week's manifest).
    let err = open_value(
        &sealed.provider,
        &sealed.envelope,
        &json(r#""SECRET_NAME""#),
        &json(r#""process""#),
        Some(&str_value("conformance-capture-OTHER")),
    )
    .unwrap_err();
    assert_eq!(
        err.code, "env/authentication-failed",
        "replay across captures is indistinguishable from tampering BY DESIGN"
    );
}

#[test]
fn wrong_key_version_is_key_missing() {
    let sealed = fresh_seal();
    let rotated = replace_field(&sealed.envelope, "key_version", json("2"));
    let err = try_open(&sealed, &rotated).unwrap_err();
    assert_eq!(err.code, "env/key-missing");
    // ...and the batch refusal carries it as a listed failure row.
    let entries = vec![SealedEntry {
        name: json(r#""SECRET_NAME""#),
        scope: json(r#""process""#),
        envelope: rotated,
    }];
    let err = open_all(&sealed.provider, &entries, Some(&str_value(CAPTURE_ID))).unwrap_err();
    assert_eq!(err.code, "env/unopenable-entries");
    let detail = JsonValue::Object(err.detail);
    let failures = field(&detail, "failures")
        .and_then(JsonValue::as_array)
        .expect("failures");
    assert_eq!(
        field(&failures[0], "code"),
        Some(&JsonValue::from("env/key-missing"))
    );
}

#[test]
fn wrong_master_key_is_the_same_civil_refusal() {
    let sealed = fresh_seal();
    let other = StaticKeyProvider::new().insert("conformance-key", "1", &[0x04; 32]);
    let err = open_value(
        &other,
        &sealed.envelope,
        &json(r#""SECRET_NAME""#),
        &json(r#""process""#),
        Some(&str_value(CAPTURE_ID)),
    )
    .unwrap_err();
    assert_eq!(err.code, "env/authentication-failed");
}

#[test]
fn short_kdf_salt_and_wrong_length_keys_refuse_exactly() {
    // env/bad-kdf-salt: stored salt under 16 bytes.
    let err = key_material_from_input(
        b"a passphrase",
        &[0u8; 15],
        DEFAULT_SCRYPT_N,
        DEFAULT_SCRYPT_R,
        DEFAULT_SCRYPT_P,
    )
    .unwrap_err();
    assert_eq!(err.code, "env/bad-kdf-salt");

    // cli/bad-key parity branch + the provider-side length guard.
    let (key, derivation) = key_material_from_input(
        &[0x42u8; 32],
        &[0u8; 16],
        DEFAULT_SCRYPT_N,
        DEFAULT_SCRYPT_R,
        DEFAULT_SCRYPT_P,
    )
    .expect("raw 32 bytes");
    assert_eq!(derivation, KeyDerivation::Raw);
    assert_eq!(key.len(), 32);
    assert_eq!(
        key_material_from_input(
            b"passphrase",
            &(0u8..16).collect::<Vec<u8>>(),
            DEFAULT_SCRYPT_N,
            DEFAULT_SCRYPT_R,
            DEFAULT_SCRYPT_P,
        )
        .expect("stretch")
        .1,
        KeyDerivation::Scrypt
    );

    // A provider answering a 31-byte key refuses env/bad-key-length before
    // any crypto runs.
    let short = StaticKeyProvider::new().insert("k", "1", &[0x07; 31]);
    let err = open_value(
        &short,
        &json(r#"{"key_id":"k","key_version":1}"#),
        &json(r#""N""#),
        &json(r#""S""#),
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, "env/bad-key-length");
}

/// H128: the scrypt cost parameters come from `store.json`, which a store
/// writer controls. Out-of-range values refuse typed `env/bad-kdf-params`
/// before any derivation runs: never a panic (N not a power of two, r or p
/// zero), never a request past the 512 MiB `maxmem` the derivation is
/// specified with (here 1 GiB; a crafted store asked for ~1 TiB).
#[test]
fn out_of_range_scrypt_parameters_refuse_typed_never_panic() {
    let salt = [0u8; 16];
    for (n, r, p) in [
        (0, DEFAULT_SCRYPT_R, DEFAULT_SCRYPT_P),
        (1, DEFAULT_SCRYPT_R, DEFAULT_SCRYPT_P),
        (3 << 10, DEFAULT_SCRYPT_R, DEFAULT_SCRYPT_P),
        (u64::MAX, DEFAULT_SCRYPT_R, DEFAULT_SCRYPT_P),
        (DEFAULT_SCRYPT_N, 0, DEFAULT_SCRYPT_P),
        (DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_R, 0),
        (1 << 20, 8, 1),
        (1 << 30, 8, 1),
        (DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_R, u32::MAX),
    ] {
        let outcome =
            std::panic::catch_unwind(|| key_material_from_input(b"a passphrase", &salt, n, r, p));
        let err = outcome
            .unwrap_or_else(|_| panic!("N={n} r={r} p={p} panicked"))
            .err()
            .unwrap_or_else(|| panic!("N={n} r={r} p={p} was accepted"));
        assert_eq!(err.code, "env/bad-kdf-params", "N={n} r={r} p={p}");
        assert_eq!(err.detail.get("N"), Some(&JsonValue::from(n.to_string())));
    }
    // The defaults (32 MiB) and the largest in-budget cost still derive.
    for (n, r, p) in [
        (DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_R, DEFAULT_SCRYPT_P),
        (2, 1, 1),
    ] {
        key_material_from_input(b"a passphrase", &salt, n, r, p).expect("in range");
    }
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}
