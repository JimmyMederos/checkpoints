//! Executable Wave 4 public API, privacy, and refusal snapshot.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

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

#[test]
fn cleanup_modules_are_exactly_private() {
    for (owner, modules) in [
        (
            "verify.rs",
            &["evidence", "render", "scan"][..],
        ),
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
