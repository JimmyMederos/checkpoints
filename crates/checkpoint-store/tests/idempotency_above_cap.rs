//! IDEMPOTENCY ABOVE THE OLD GLOBAL CAP.
//!
//! The deleted `DEDUP_REHASH_BUDGET` constant imposed a global 256 MiB
//! ceiling on the dedup rehash — justified by "capture refuses larger
//! files", which the role-based budget design
//! forbids (custom lane manifests may
//! legally exceed the FILES per-file cap; the FILES 256 MiB ceiling is NOT
//! CAS law). Worse, the cap broke publication idempotency above it: the
//! first publish of a larger object succeeded, but republishing identical
//! bytes hit `fs/budget-exceeded` inside the rehash instead of deduping.
//!
//! These tests prove the ROLE-DERIVED protocol: the rehash budget is exactly
//! `bytes.len()` — the size the publishing call itself holds — so identical
//! bytes of ANY size publish identically twice (`deduped = false`, then
//! `deduped = true`) with O(1) buffered memory in the write path.

use checkpoint_format::sha256_hex;
use checkpoint_store::{PublishedReceipt, Publisher};

// ---------------------------------------------------------------------------
// Independent SHA-256 (test-local, no dependency on checkpoint-format's
// wrapper): verified below against the FIPS 180-4 vectors before use.
// ---------------------------------------------------------------------------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn independent_sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let (blocks, rem) = data.as_chunks::<64>();
    for block in blocks {
        compress(&mut h, block);
    }
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let pad = if rem.len() < 56 { 64 } else { 128 };
    tail[pad - 8..pad].copy_from_slice(&bit_len.to_be_bytes());
    for block in tail[..pad].as_chunks::<64>().0 {
        compress(&mut h, block);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn compress(h: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The independent implementation must agree with the crate's wrapper on
/// the standard vectors before the big test trusts it.
#[test]
fn independent_sha256_matches_known_vectors() {
    assert_eq!(
        hex(&independent_sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(&independent_sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // A multi-block input crossing the 55/56-byte padding boundary and a
    // 64-byte-exact input exercise both tail-padding arms.
    let long: Vec<u8> = (0..200u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(hex(&independent_sha256(&long)), sha256_hex(&long));
    let exact: Vec<u8> = vec![7u8; 64];
    assert_eq!(hex(&independent_sha256(&exact)), sha256_hex(&exact));
}

// ---------------------------------------------------------------------------
// The idempotency proof itself.
// ---------------------------------------------------------------------------

/// Deterministic cheap pattern (NOT random): a 64 KiB tile built from a
/// counter, replicated to the target size. Replication keeps construction
/// at one 64 KiB tile + one memcpy per tile — no per-byte work.
fn pattern_bytes(total: usize) -> Vec<u8> {
    const TILE: usize = 64 * 1024;
    let mut tile = Vec::with_capacity(TILE);
    let mut state = 0x9e37_79b9_u32;
    while tile.len() < TILE {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        tile.extend_from_slice(&state.to_le_bytes());
    }
    let mut out = Vec::with_capacity(total);
    while out.len() < total {
        let take = TILE.min(total - out.len());
        out.extend_from_slice(&tile[..take]);
    }
    out
}

/// PUBLICATION IDEMPOTENCY ABOVE THE OLD CAP: 264 MiB (> 256 MiB, the
/// deleted global ceiling) publishes successfully TWICE — fresh receipt,
/// then a deduped receipt naming the same address — with the dedup rehash
/// bounded by the payload size itself (role-derived), never a fixed cap.
///
/// Transient memory honesty: this test materializes ONE 264 MiB payload
/// Vec because `publish_bytes` takes `&[u8]`; the WRITE PATH itself never
/// duplicates it (staging streams the slice to disk; the dedup rehash
/// streams back under a `bytes.len()` budget).
#[test]
fn publishing_above_the_old_global_cap_is_idempotent() {
    const MIB: usize = 1024 * 1024;
    const TARGET: usize = 264 * MIB;

    let root = std::env::temp_dir().join(format!(
        "ckpt-store-idempotency-{}-{}-{}",
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let _guard = RemoveTree(root.clone());

    let pubr = Publisher::open(&root).unwrap();

    let bytes = pattern_bytes(TARGET);
    assert_eq!(bytes.len(), TARGET);

    // Expected address computed INDEPENDENTLY of the publisher's own
    // hashing (test-local FIPS 180-4 implementation, vector-checked above).
    let expected = hex(&independent_sha256(&bytes));

    let first: PublishedReceipt = pubr.publish_bytes("big-lane-blob", &bytes).unwrap();
    assert!(!first.deduped, "first publish must be fresh");
    assert_eq!(first.size as usize, TARGET);
    // The address equals BOTH the independent implementation's digest and
    // the crate wrapper's (cross-check of the two on the full payload).
    assert_eq!(first.hash.as_str(), expected, "fresh receipt");
    assert_eq!(first.hash.as_str(), sha256_hex(&bytes));

    // The bytes really sit at their content address.
    let at_address = root.join(format!(
        "objects/{}/{}",
        first.hash.shard(),
        first.hash.as_str()
    ));
    let stored = std::fs::File::open(&at_address).unwrap();
    assert_eq!(stored.metadata().unwrap().len() as usize, TARGET);

    // REPUBLISH OF IDENTICAL BYTES: must DEDUP (not refuse with a budget
    // error, not republish) — idempotency above the old 256 MiB cap.
    let second: PublishedReceipt = pubr.publish_bytes("big-lane-blob", &bytes).unwrap();
    assert!(second.deduped, "republish of identical bytes must dedup");
    assert_eq!(second.hash.as_str(), first.hash.as_str());
    assert_eq!(second.size, first.size);

    // Exactly one object on disk, still intact at its address.
    let shard_entries = std::fs::read_dir(at_address.parent().unwrap())
        .unwrap()
        .count();
    assert_eq!(shard_entries, 1, "dedup must not duplicate the object");

    // No staging leftovers from either pass.
    let leftovers: Vec<String> = std::fs::read_dir(root.join("tmp"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(leftovers.is_empty(), "tmp swept, got {leftovers:?}");
}

struct RemoveTree(std::path::PathBuf);

impl Drop for RemoveTree {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

// ---------------------------------------------------------------------------
// STRUCTURAL ASSERTION: no fixed byte ceiling may return to publish.rs.
//
// Greps-level guarantee backing the honest-size fallback documented in the
// lane report: even if the sandbox could not sustain the full 264 MiB run,
// these assertions hold at any CI scale.
// ---------------------------------------------------------------------------

#[test]
fn publish_rs_carries_no_fixed_byte_ceiling() {
    let source = include_str!("../src/publish.rs");

    // The deleted global constant stays deleted.
    assert!(
        !source.contains("DEDUP_REHASH_BUDGET"),
        "the global dedup rehash budget constant must stay deleted"
    );
    // No FILES-cap coupling: neither the capture ceiling constant's name nor
    // a literal 256 MiB spelling may appear in the publication path.
    assert!(
        !source.contains("MAX_CAPTURE_FILE_BYTES"),
        "publication must not couple to the FILES capture ceiling"
    );
    for literal in ["256 * 1024 * 1024", "268435456", "256 * MIB"] {
        assert!(
            !source.contains(literal),
            "fixed byte ceiling {literal} must not return to publish.rs"
        );
    }

    // And the role-derived coupling IS present: the rehash budget is sized
    // from the call's own expected length, and the fresh-publish receipt
    // proof (expected_content) is wired on object publication.
    assert!(
        source.contains("bytes: expected_len"),
        "dedup rehash budget must be derived from the call (bytes.len())"
    );
    assert!(
        source.contains("expected_content: Some(ContentExpectation"),
        "fresh publishes must carry the receipt-proof expectation"
    );
}
