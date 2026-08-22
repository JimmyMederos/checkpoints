//! Entropy fail-closed law: a failing source refuses, never degrades.
//!
//! Gate 2 wave-1 writer-hardening killing tests for the `M8` mutation
//! ("reintroduce deterministic fallback in the production source").
//!
//! The [`EntropySource`] seam (production impl: [`GetrandomSource`] over
//! getrandom) threads through BOTH entropy-consuming paths:
//!
//! - the KDF-salt draw — `new_kdf_settings` mints its 16 salt bytes via
//!   `rand::random_bytes(16)?`, which routes through the same source-
//!   parameterized core pinned here; init propagates that `?` verbatim, so
//!   a refused draw refuses the bootstrap (its logic is untouched by this
//!   lane and carries no fallback of its own);
//! - the staging-name mint — `Publisher::open_with_entropy` +
//!   `publish_bytes`, exercised here end to end.
//!
//! A failing source must surface the typed `random/entropy-unavailable`
//! refusal out of both paths — NOT a panic, NOT Ok-with-predictable-bytes.
//! Under the mutation (any deterministic fallback swallowing the error in
//! the production source or its consumers) these tests turn RED: an Ok
//! return or a panic both fail them.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_store::{
    fill_random_from, random_bytes_from, EntropySource, GetrandomSource, Publisher,
};

/// The fault: every draw fails typed. No fallback bytes exist here — the
/// production side must not have any either.
struct FailingSource;

impl EntropySource for FailingSource {
    fn fill(&self, _buf: &mut [u8]) -> Result<(), CheckpointError> {
        Err(refusal(
            "random/entropy-unavailable",
            "test double: OS entropy unavailable",
            JsonObject::new(),
        ))
    }
}

fn temp_root(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-entropy-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// THE KDF-SALT PATH: the exact draw shape `new_kdf_settings` performs
/// (`random_bytes(16)?`) refuses typed when the source fails.
#[test]
fn failing_entropy_refuses_the_kdf_salt_draw_typed() {
    let err = random_bytes_from(&FailingSource, 16).unwrap_err();
    assert_eq!(err.code, "random/entropy-unavailable", "{err}");
    assert_eq!(
        err.kind,
        checkpoint_format::ErrorKind::Refusal,
        "fail-closed must be a refusal, not an io-class error or a panic"
    );

    // Same law one level down, on the raw fill primitive.
    let mut buf = [0u8; 8];
    let err = fill_random_from(&FailingSource, &mut buf).unwrap_err();
    assert_eq!(err.code, "random/entropy-unavailable", "{err}");
}

/// THE STAGING-NAME PATH: a publisher carrying the failing source refuses
/// `publish_bytes` typed — end to end through the public API. No panic (a
/// panic IS a failing test here), no deterministic name minted, nothing
/// written, tmp/ empty.
#[test]
fn failing_entropy_refuses_the_publish_staging_path_typed() {
    let root = temp_root("publish-refusal");
    let publisher = Publisher::open_with_entropy(&root, Arc::new(FailingSource)).unwrap();

    let err = publisher
        .publish_bytes("blob", b"needs-a-random-staging-name")
        .unwrap_err();
    assert_eq!(err.code, "random/entropy-unavailable", "{err}");

    // Nothing was staged or published anywhere.
    assert!(!root.join("objects").exists(), "no object may be written");
    if let Ok(entries) = std::fs::read_dir(root.join("tmp")) {
        let leftovers: Vec<String> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(leftovers.is_empty(), "tmp swept, got {leftovers:?}");
    }

    std::fs::remove_dir_all(&root).unwrap();
}

/// PRODUCTION SOURCE SANITY: `GetrandomSource` delivers real, fresh entropy
/// through the public seam — two draws differ. If the production source ever
/// collapsed onto deterministic bytes, this pins the observable difference;
/// combined with the refusal tests above it leaves no room for a silent
/// fallback between source and consumer.
#[test]
fn getrandom_source_draws_fresh_bytes_through_the_seam() {
    let a = random_bytes_from(&GetrandomSource, 32).unwrap();
    let b = random_bytes_from(&GetrandomSource, 32).unwrap();
    assert_ne!(a, b);
}
