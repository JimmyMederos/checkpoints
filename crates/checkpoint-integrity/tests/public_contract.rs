//! Executable public API, privacy, and refusal snapshot.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::{CheckpointError, JsonValue};
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryMeta};
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::envelope::{KeyDerivation, KeyProvider, SealedEntry, StaticKeyProvider};
use checkpoint_integrity::receipts::{GoneExplanation, StoreFs};
use zeroize::Zeroizing;

#[test]
fn frozen_root_and_module_surfaces_compile() {
    {
        #[allow(unused_imports)]
        use checkpoint_integrity::crypto::{
            gcm256_open, gcm256_seal, hkdf_sha256, random_bytes, same_secret, scrypt,
            DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R, KEY_BYTES, NONCE_BYTES,
            SALT_BYTES, TAG_BYTES,
        };
    }
    {
        #[allow(unused_imports)]
        use checkpoint_integrity::envelope::{
            key_from_passphrase, key_material_from_input, open_all, open_value, same_secret,
            seal_value, KeyDerivation, KeyProvider, SealedEntry, StaticKeyProvider,
            DEFAULT_SCRYPT_N, DEFAULT_SCRYPT_P, DEFAULT_SCRYPT_R,
        };
    }
    {
        #[allow(unused_imports)]
        use checkpoint_integrity::prove::{
            prove_checkpoint, prove_checkpoint_for_testing, render_prove, ENTRY_CANNOT_TELL,
            ENTRY_MATCHED, ENTRY_MISSING, ENTRY_SAMPLE, ENTRY_WRONG_BYTES, NOT_PROVED, PROVED,
            PROVE_CANNOT_TELL, PROVE_SCHEMA_VERSION,
        };
    }
    {
        #[allow(unused_imports)]
        use checkpoint_integrity::receipts::{
            explain_missing_object, quarantine_copy, why_it_is_gone, GoneExplanation, StoreFs,
            GONE_PLANNED, GONE_RETIRED, GONE_UNEXPLAINED, GONE_UNREADABLE,
        };
    }
    {
        #[allow(unused_imports)]
        use checkpoint_integrity::verify::{
            classify_error_code, format_bytes, render_verify, verify_store, CANNOT_TELL_CODES,
            FINDING_SAMPLE, VERIFY_CANNOT_TELL, VERIFY_DAMAGED, VERIFY_INTACT, VERIFY_RETIRED,
            VERIFY_SCHEMA_VERSION,
        };
    }
    {
        #[allow(unused_imports)]
        use checkpoint_integrity::{
            key_from_passphrase, prove_checkpoint, render_prove, render_verify, verify_store,
            KeyProvider, StaticKeyProvider, CANNOT_TELL_CODES, NOT_PROVED, PROVED,
            PROVE_CANNOT_TELL, VERIFY_SCHEMA_VERSION,
        };
    }
}

// The explicit types are the contract under test; hiding them behind inferred
// calls would stop this snapshot from detecting signature drift.
#[allow(clippy::type_complexity)]
#[test]
fn frozen_function_signatures_and_data_shapes_compile() {
    use checkpoint_integrity::{b64, crypto, envelope, prove, receipts, verify};

    let _: fn(&str) -> Vec<u8> = b64::decode_lenient;
    let _: fn(&[u8]) -> String = b64::encode_standard;

    let _: fn(&[u8], &[u8], &[u8], usize) -> Vec<u8> = crypto::hkdf_sha256;
    let _: fn(&[u8], &[u8], u64, u32, u32, usize) -> Vec<u8> = crypto::scrypt;
    let _: fn(usize) -> Vec<u8> = crypto::random_bytes;
    let _: fn(&[u8; 32], &[u8; 12], &[u8], &[u8]) -> (Vec<u8>, [u8; 16]) = crypto::gcm256_seal;
    let _: fn(&[u8; 32], &[u8; 12], &[u8], &[u8], &[u8; 16]) -> Option<Vec<u8>> =
        crypto::gcm256_open;
    let _: fn(&[u8], &[u8]) -> bool = crypto::same_secret;

    let _: fn() -> StaticKeyProvider = StaticKeyProvider::new;
    let _: fn(StaticKeyProvider, &str, &str, &[u8]) -> StaticKeyProvider =
        StaticKeyProvider::insert;
    let _: fn(&str, &[u8], u64, u32, u32) -> Result<Vec<u8>, CheckpointError> =
        envelope::key_from_passphrase;
    let _: fn(
        &dyn KeyProvider,
        &JsonValue,
        &JsonValue,
        &JsonValue,
        &JsonValue,
        Option<&JsonValue>,
        &str,
    ) -> Result<JsonValue, CheckpointError> = envelope::seal_value;
    let _: fn(&str, &str) -> bool = envelope::same_secret;
    let _: fn(
        &[u8],
        &[u8],
        u64,
        u32,
        u32,
    ) -> Result<(Zeroizing<Vec<u8>>, KeyDerivation), CheckpointError> =
        envelope::key_material_from_input;
    let _: fn(
        &dyn KeyProvider,
        &JsonValue,
        &JsonValue,
        &JsonValue,
        Option<&JsonValue>,
    ) -> Result<Vec<u8>, CheckpointError> = envelope::open_value;
    let _: fn(
        &dyn KeyProvider,
        &[SealedEntry],
        Option<&JsonValue>,
    ) -> Result<Vec<JsonValue>, CheckpointError> = envelope::open_all;
    let _ = SealedEntry {
        name: JsonValue::Null,
        scope: JsonValue::Null,
        envelope: JsonValue::Null,
    };
    fn provider_call(
        provider: &dyn KeyProvider,
        key_id: &JsonValue,
        key_version: &JsonValue,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        provider.get_key(key_id, key_version)
    }
    let _: fn(
        &dyn KeyProvider,
        &JsonValue,
        &JsonValue,
    ) -> Result<Option<Vec<u8>>, CheckpointError> = provider_call;

    fn prove_calls(store: &StoreReader, path: &Path) {
        let now = 0.0;
        let _: Result<JsonValue, Error> =
            prove::prove_checkpoint(store, None, Some(path), false, Some(path), move || now);
        let sabotage = |_path: &Path| {};
        let now = 0.0;
        let _: Result<JsonValue, Error> = prove::prove_checkpoint_for_testing(
            store,
            None,
            Some(path),
            false,
            Some(path),
            move || now,
            Some(&sabotage),
        );
    }
    let _: fn(&StoreReader, &Path) = prove_calls;
    let _: fn(&JsonValue) -> Vec<String> = prove::render_prove;

    let _: fn(&Path) -> StoreFs = StoreFs::open;
    let _: fn(&StoreFs, &str) -> Result<Option<Vec<DirEntryInfo>>, CheckpointError> =
        StoreFs::read_dir;
    let _: fn(&StoreFs, &str, ByteBudget) -> Result<Option<Vec<u8>>, CheckpointError> =
        StoreFs::read_file;
    let _: fn(&StoreFs, &str) -> Result<Option<EntryMeta>, CheckpointError> = StoreFs::metadata;
    let _: fn(&StoreFs, &str, ByteBudget) -> Result<Option<(u64, String)>, CheckpointError> =
        StoreFs::hash_file;
    let _: fn(&StoreFs, &Path, &str) -> Option<PathBuf> = receipts::quarantine_copy;
    let _: fn(&StoreFs, &Path, &str, &str) -> GoneExplanation = receipts::explain_missing_object;
    let _: fn(&GoneExplanation) -> String = receipts::why_it_is_gone;
    let _ = GoneExplanation {
        state: receipts::GONE_UNEXPLAINED,
        run: None,
        at: JsonValue::Null,
        reason: JsonValue::Null,
        detail: None,
    };

    let _: fn(&str) -> &'static str = verify::classify_error_code;
    fn verify_call(
        store: &StoreReader,
        provider: Option<&dyn KeyProvider>,
    ) -> Result<JsonValue, Error> {
        let now = 0.0;
        verify::verify_store(store, provider, true, move || now)
    }
    let _: fn(&StoreReader, Option<&dyn KeyProvider>) -> Result<JsonValue, Error> = verify_call;
    let _: fn(i64) -> String = verify::format_bytes;
    let _: fn(&JsonValue) -> Vec<String> = verify::render_verify;

    assert_eq!(crypto::KEY_BYTES, 32);
    assert_eq!(crypto::SALT_BYTES, 16);
    assert_eq!(crypto::NONCE_BYTES, 12);
    assert_eq!(crypto::TAG_BYTES, 16);
    assert!(matches!(KeyDerivation::Raw, KeyDerivation::Raw));
    assert!(matches!(KeyDerivation::Scrypt, KeyDerivation::Scrypt));
    assert_eq!(
        (
            crypto::DEFAULT_SCRYPT_N,
            crypto::DEFAULT_SCRYPT_R,
            crypto::DEFAULT_SCRYPT_P
        ),
        (1 << 15, 8, 1)
    );
    assert_eq!((prove::PROVE_SCHEMA_VERSION, prove::ENTRY_SAMPLE), (1, 10));
    assert_eq!(
        (verify::VERIFY_SCHEMA_VERSION, verify::FINDING_SAMPLE),
        (1, 12)
    );
}

#[test]
fn cleanup_modules_are_exactly_private() {
    for (owner, modules) in [
        ("verify.rs", &["evidence", "render", "scan"][..]),
        (
            "prove.rs",
            &["compare", "orchestration", "readback", "render", "target"][..],
        ),
    ] {
        let text = fs::read_to_string(source_root().join(owner)).expect("read owner");
        for module in modules {
            assert!(
                text.lines()
                    .any(|line| line.trim() == format!("mod {module};")),
                "{owner} must privately own {module}"
            );
            assert!(
                !text
                    .lines()
                    .any(|line| line.trim() == format!("pub mod {module};")),
                "{owner} must not publish {module}"
            );
        }
    }
}

#[test]
fn integrity_owned_refusal_snapshot_is_exact() {
    let mut files = Vec::new();
    rust_files(&source_root(), &mut files);
    let mut found = BTreeSet::new();
    for file in files {
        let source = fs::read_to_string(file).expect("read source");
        for quoted in source.split('"').skip(1).step_by(2) {
            if refusal_shape(quoted) {
                found.insert(quoted.to_string());
            }
        }
    }
    let expected: BTreeSet<String> = [
        "cli/bad-key",
        "env/authentication-failed",
        "env/bad-kdf-params",
        "env/bad-kdf-salt",
        "env/bad-key-length",
        "env/envelope-malformed",
        "env/key-missing",
        "env/no-capture-id",
        "env/unknown-key",
        "env/unknown-key-version",
        "env/unopenable-entries",
        "fs/budget-exceeded",
        "fs/type-mismatch",
        "json/too-deep",
        "prove/no-files-lane",
        "prove/restore-cannot-tell",
        "prove/restore-refused",
        "prove/target-inside-store",
        "prove/target-not-empty",
        "receipts/torn-interior",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(found, expected);
}

fn refusal_shape(value: &str) -> bool {
    let Some((family, code)) = value.split_once('/') else {
        return false;
    };
    matches!(family, "cli" | "env" | "fs" | "json" | "prove" | "receipts")
        && !code.is_empty()
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.file_name().is_some_and(|n| n != "tests.rs")
            && path.extension().is_some_and(|e| e == "rs")
        {
            out.push(path);
        }
    }
}
