//! DEDUP RECEIPT GUARDS.
//!
//! Without them, `publish_bytes` returned `deduped: true`
//! from address presence + content verification alone — no root-binding
//! revalidation, no continuously-held opened handle, no final-address
//! witness. A swapped root certified hashes of a DETACHED tree; a swapped
//! final name certified stale truth.
//!
//! These tests pin each guard of the corrected dedup chain, in order:
//!
//! 1. PRE `revalidate_binding` (root replaced BEFORE the call);
//! 2. POST `revalidate_binding` (root swapped INSIDE the probe, after
//!    content verified);
//! 3. FINAL ADDRESS WITNESS inode compare (final name → different regular
//!    file inside the probe);
//! 4. FINAL ADDRESS WITNESS no-follow (final name → symlink inside the
//!    probe; target never followed);
//! 5. CONTINUOUS HANDLE (same-length attacker bytes planted after the held
//!    handle is witnessed must NOT be what gets hashed — the digest still
//!    matches the address, so the refusal is the witness's
//!    `cas/address-unverified`, not the hash's `cas/corrupt-object`);
//! 6. regression pins: happy dedup unchanged; corrupt-occupant refusals
//!    keep the byte-for-byte detail shape.
//!
//! Deterministic injection follows the established probe conventions
//! (`InitAuthorityProbe`, `EntropySource`) via `DedupProbe` +
//! `Publisher::open_with_probe`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use checkpoint_format::sha256_hex;
use checkpoint_store::publish::{DedupProbe, Publisher};

fn temp_root(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-dedup-guards-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// A store at `<base>/store` plus its publisher, so tests can swap the
/// root NAME while the publisher holds the witnessed handle.
struct SwappableStore {
    base: PathBuf,
    store: PathBuf,
}

impl SwappableStore {
    fn new(label: &str) -> Self {
        let base = temp_root(label);
        let store = base.join("store");
        std::fs::create_dir(&store).unwrap();
        SwappableStore { base, store }
    }

    /// The adversarial swap: rename the witnessed root away, plant a fresh
    /// directory at its name.
    fn swap(&self) {
        self.try_swap().unwrap();
    }

    /// The same swap, reporting whether the OS allowed it. Windows refuses to
    /// rename a directory while a handle is open inside it.
    fn try_swap(&self) -> std::io::Result<()> {
        let old = self.base.join("store-old");
        std::fs::rename(&self.store, &old)?;
        std::fs::create_dir(&self.store).unwrap();
        Ok(())
    }

    fn publisher(&self) -> Publisher {
        Publisher::open(&self.store).unwrap()
    }

    fn publisher_with(&self, probe: Arc<dyn DedupProbe>) -> Publisher {
        Publisher::open_with_probe(&self.store, probe).unwrap()
    }

    fn object_address(&self, bytes: &[u8]) -> PathBuf {
        let hash = sha256_hex(bytes);
        self.store.join(format!("objects/{}/{}", &hash[..2], hash))
    }

    /// The replacement tree must hold nothing: dedup has no write effects,
    /// so emptiness proves nothing escaped into the visible store.
    fn assert_replacement_tree_empty(&self) {
        let planted: Vec<String> = std::fs::read_dir(&self.store)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(planted.is_empty(), "replacement tree got {planted:?}");
    }
}

impl Drop for SwappableStore {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

// ---------------------------------------------------------------------------
// Guard 1 — PRE root-binding revalidation.
// ---------------------------------------------------------------------------

/// Root replaced BEFORE the dedup call. Additionally plants CORRUPT
/// occupant bytes in the soon-to-be-detached tree first: under the correct
/// guard ORDER the PRE revalidation fires BEFORE anything is read, so the
/// verdict is `fs/root-identity-changed`; an implementation that skips PRE
/// and reads the detached tree anyway hits the corrupt occupant and answers
/// `cas/corrupt-object` instead.
#[test]
fn root_replaced_before_dedup_refuses_typed_and_certifies_nothing() {
    let st = SwappableStore::new("pre-revalidate");
    let pubr = st.publisher();
    let bytes = b"guard-one-payload";
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);

    // Corrupt the occupant in the soon-to-be-detached tree…
    std::fs::write(st.object_address(bytes), b"corrupt-in-detached-tree").unwrap();
    // …then swap the root name for a fresh directory.
    st.swap();

    let err = pubr.publish_bytes("blob", bytes).unwrap_err();
    assert_eq!(err.code, "fs/root-identity-changed", "{err}");
    st.assert_replacement_tree_empty();
}

// ---------------------------------------------------------------------------
// Guard 2 — POST root-binding revalidation.
// ---------------------------------------------------------------------------

/// Root swapped DURING verification, between content verification and the
/// witness legs (`on_content_verified`). Without the POST revalidation the
/// verified-but-detached truth would earn `deduped: true`; with it, typed
/// refusal and NO receipt.
#[test]
fn root_swapped_after_content_verified_refuses_and_issues_no_dedup_receipt() {
    struct SwapOnVerified(SwappableStore, Arc<std::sync::atomic::AtomicBool>);
    impl DedupProbe for SwapOnVerified {
        fn on_content_verified(&self, _hash: &str) {
            let swapped = self.0.try_swap();
            // Unix always allows it; Windows refuses while the dedup holds the
            // object open inside the store (asserted below).
            assert!(swapped.is_ok() || cfg!(windows), "{swapped:?}");
            self.1.store(swapped.is_ok(), Ordering::SeqCst);
        }
    }

    let st = SwappableStore::new("post-revalidate");
    let pubr = st.publisher();
    let bytes = b"guard-two-payload";
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);

    let swapped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probed = st.publisher_with(Arc::new(SwapOnVerified(
        SwappableStore {
            base: st.base.clone(),
            store: st.store.clone(),
        },
        Arc::clone(&swapped),
    )));
    let result = probed.publish_bytes("blob", bytes);
    if swapped.load(Ordering::SeqCst) {
        let err = result.unwrap_err();
        assert_eq!(err.code, "fs/root-identity-changed", "{err}");
        st.assert_replacement_tree_empty();
    } else {
        // Windows: the OS would not let the root be swapped under the open
        // object, so nothing was detached and the dedup is genuine.
        if !cfg!(windows) {
            panic!("the root swap must succeed off Windows");
        }
        assert!(result.unwrap().deduped);
    }
}

// ---------------------------------------------------------------------------
// Guard 3 — FINAL ADDRESS WITNESS inode compare.
// ---------------------------------------------------------------------------

/// Final name replaced inside the probe by a DIFFERENT regular file: the
/// content leg verified the ORIGINAL inode through the held handle, so the
/// fresh-walk reopen sees a different inode and refuses typed
/// `cas/address-unverified` (reason `identity`). The attacker's content is
/// never certified as a dedup receipt and never overwritten.
#[test]
fn final_name_replaced_by_a_regular_file_inside_dedup_refuses_typed() {
    struct ReplaceFinal(PathBuf, Vec<u8>);
    impl DedupProbe for ReplaceFinal {
        fn on_content_verified(&self, _hash: &str) {
            // A true REPLACEMENT — a fresh inode at the name (unlink first;
            // truncate-in-place would keep the inode and be invisible to an
            // identity witness).
            let _ = std::fs::remove_file(&self.0);
            std::fs::write(&self.0, &self.1).unwrap();
        }
    }

    let st = SwappableStore::new("witness-file");
    let bytes = b"guard-three-payload";
    let attacker_bytes = b"attacker-content-at-address".to_vec();

    let pubr = st.publisher();
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);

    let address = st.object_address(bytes);
    let probed = st.publisher_with(Arc::new(ReplaceFinal(
        address.clone(),
        attacker_bytes.clone(),
    )));
    let err = probed.publish_bytes("blob", bytes).unwrap_err();
    if cfg!(windows) {
        // Windows has no public file identity (`backend::file_identity` is
        // `None` there by design), so the inode leg cannot fire. The content
        // leg refuses instead: the freshly reopened name is hashed again
        // under the expected-length budget, and the attacker's file is longer.
        assert_eq!(err.code, "fs/budget-exceeded", "{err}");
    } else {
        assert_eq!(err.code, "cas/address-unverified", "{err}");
        assert_eq!(
            err.detail.get("reason").and_then(|v| v.as_str()),
            Some("identity"),
            "detail: {:?}",
            err.detail
        );
    }

    // The attacker content stands untouched — refused, not repaired.
    assert_eq!(std::fs::read(&address).unwrap(), attacker_bytes);
}

// ---------------------------------------------------------------------------
// Guard 4 — FINAL ADDRESS WITNESS no-follow.
// ---------------------------------------------------------------------------

/// Final name replaced inside the probe by a SYMLINK pointing outside the
/// root: refused typed, and the link target is NEVER followed — the
/// no-follow reopen refuses before any read, surfacing reason `type`.
#[cfg(unix)]
#[test]
fn final_name_replaced_by_a_symlink_inside_dedup_refuses_without_following() {
    struct LinkFinal(PathBuf, PathBuf);
    impl DedupProbe for LinkFinal {
        fn on_content_verified(&self, _hash: &str) {
            let _ = std::fs::remove_file(&self.0);
            std::os::unix::fs::symlink(&self.1, &self.0).unwrap();
        }
    }

    let st = SwappableStore::new("witness-symlink");
    let outside = st.base.join("outside-target");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("sentinel"), b"never-followed").unwrap();

    let bytes = b"guard-four-payload";
    let pubr = st.publisher();
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);

    let address = st.object_address(bytes);
    let probed = st.publisher_with(Arc::new(LinkFinal(
        address.clone(),
        outside.join("sentinel"),
    )));
    let err = probed.publish_bytes("blob", bytes).unwrap_err();
    assert_eq!(err.code, "cas/address-unverified", "{err}");
    // reason `type`: the no-follow reopen REFUSED the terminal symlink —
    // had the target been followed it would have opened fine and the
    // verdict would be the identity leg instead.
    assert_eq!(
        err.detail.get("reason").and_then(|v| v.as_str()),
        Some("type"),
        "detail: {:?}",
        err.detail
    );
    // The sentinel stands untouched.
    assert_eq!(
        std::fs::read(outside.join("sentinel")).unwrap(),
        b"never-followed"
    );
    let entries: Vec<String> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries, vec!["sentinel".to_string()]);
}

// ---------------------------------------------------------------------------
// Guard 5 — CONTINUOUS HANDLE: the hash reads THE witnessed inode.
// ---------------------------------------------------------------------------

/// Same-length attacker bytes planted AFTER the held handle is witnessed
/// (`on_object_opened`) but BEFORE hashing: the correct implementation
/// hashes THROUGH THE HELD HANDLE, so the digest still matches the address
/// and verification proceeds to the final-address witness — which refuses
/// typed `cas/address-unverified`. An implementation that re-opens per step
/// would hash the ATTACKER bytes and answer the hash leg's
/// `cas/corrupt-object` instead — this pinned code kills that mutation.
#[test]
fn same_length_swap_before_hash_hashes_the_witnessed_inode_not_the_path() {
    struct SwapAfterOpen(PathBuf, &'static [u8]);
    impl DedupProbe for SwapAfterOpen {
        fn on_object_opened(&self, _hash: &str) {
            // A true REPLACEMENT — a fresh inode at the name. (Truncate-in-
            // place would mutate the very inode the held handle pins, which
            // the hash leg then honestly reports as corrupt.)
            let _ = std::fs::remove_file(&self.0);
            std::fs::write(&self.0, self.1).unwrap();
        }
    }

    let st = SwappableStore::new("held-handle");
    let bytes = b"equal-length-A"; // same length as the attacker payload below
    let attacker = b"equal-length-B";
    assert_eq!(bytes.len(), attacker.len());

    let pubr = st.publisher();
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);

    let address = st.object_address(bytes);
    let probed = st.publisher_with(Arc::new(SwapAfterOpen(address.clone(), attacker)));
    let err = probed.publish_bytes("blob", bytes).unwrap_err();
    if cfg!(windows) {
        // No public file identity on Windows (see the twin above): the
        // content leg hashes the swapped-in bytes, which are the same length
        // but not the object, and refuses `cas/corrupt-object`.
        assert_eq!(err.code, "cas/corrupt-object", "{err}");
    } else {
        assert_eq!(err.code, "cas/address-unverified", "{err}");
        // The held-handle hash saw the TRUE bytes (digest matched the
        // address), then the witness caught the swapped inode.
        assert_eq!(
            err.detail.get("reason").and_then(|v| v.as_str()),
            Some("identity"),
            "detail: {:?}",
            err.detail
        );
    }
    // Attacker bytes stand untouched.
    assert_eq!(std::fs::read(&address).unwrap(), attacker);
}

// ---------------------------------------------------------------------------
// Guard 6 — regression pins: happy path and refusal shapes unchanged.
// ---------------------------------------------------------------------------

/// Happy dedup is unchanged: identical bytes republish to `deduped: true`,
/// same hash, same size — now through the full guard chain.
#[test]
fn happy_dedup_still_dedupes_through_the_full_guard_chain() {
    let st = SwappableStore::new("happy-dedup");
    let pubr = st.publisher();
    let first = pubr.publish_bytes("blob", b"still-the-same").unwrap();
    assert!(!first.deduped);
    let second = pubr.publish_bytes("blob", b"still-the-same").unwrap();
    assert!(second.deduped);
    assert_eq!(second.hash, first.hash);
    assert_eq!(second.size, first.size);
}

/// Wrong-LENGTH occupant: formerly pinned as the `cas/corrupt-object
/// {actual: "size-mismatch", quarantined: null}` refusal. Corrupt-object
/// repair replaced the refuse-forever behavior: the damaged regular file is
/// quarantined and the verified bytes republished (the refusal shape
/// survives for non-file occupants and mid-verification races, which the
/// swap tests in this file still pin).
#[test]
fn wrong_length_occupant_is_repaired_not_refused() {
    let st = SwappableStore::new("shape-length");
    let pubr = st.publisher();
    let bytes = b"shape-payload";
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);

    std::fs::write(st.object_address(bytes), b"shape-payload-trailing").unwrap();

    let receipt = pubr.publish_bytes("blob", bytes).unwrap();
    assert!(!receipt.deduped);
    let quarantined = receipt
        .repaired
        .expect("repaired")
        .quarantined
        .expect("filed");
    assert_eq!(std::fs::read(st.object_address(bytes)).unwrap(), bytes);
    assert_eq!(
        std::fs::read(st.store.join(quarantined)).unwrap(),
        b"shape-payload-trailing"
    );
}

/// Same-length wrong BYTES: formerly the hash-detail refusal; now repaired
/// (see the wrong-length test above for why).
#[test]
fn wrong_bytes_occupant_is_repaired_not_refused() {
    let st = SwappableStore::new("shape-bytes");
    let pubr = st.publisher();
    let bytes = b"shape-equal-A";
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);
    assert_eq!(bytes.len(), b"shape-equal-B".len());

    std::fs::write(st.object_address(bytes), b"shape-equal-B").unwrap();

    let receipt = pubr.publish_bytes("blob", bytes).unwrap();
    let quarantined = receipt
        .repaired
        .expect("repaired")
        .quarantined
        .expect("filed");
    assert!(quarantined.contains(&sha256_hex(b"shape-equal-B")[..8]));
    assert_eq!(std::fs::read(st.object_address(bytes)).unwrap(), bytes);
}

// ---------------------------------------------------------------------------
// REVISION 4 — the freshly witnessed ADDRESS is content-verified.
// ---------------------------------------------------------------------------

/// Adversary that rewrites the occupant IN PLACE (same inode, same length,
/// different bytes) through a separately opened fd AFTER the held-handle
/// hash completed. No collision is involved: the first hash legitimately
/// matched the OLD bytes; only the fresh-witness CONTENT leg can catch it.
struct RewriteInPlace {
    path: std::path::PathBuf,
    replacement: &'static [u8],
}

impl DedupProbe for RewriteInPlace {
    fn on_content_verified(&self, _hash: &str) {
        use std::io::{Seek, Write};
        let mut fd = std::fs::OpenOptions::new()
            .write(true)
            .open(&self.path)
            .unwrap();
        fd.seek(std::io::SeekFrom::Start(0)).unwrap();
        fd.write_all(self.replacement).unwrap();
        assert_eq!(fd.metadata().unwrap().len(), self.replacement.len() as u64);
    }
}

/// Same-inode, same-length rewrite after the first hash: the identity legs
/// see an unchanged inode, the root binding matches, and WITHOUT the
/// revision-4 fresh-content hash the receipt would certify rewritten bytes
/// for which "no collision" was required by nobody. The fresh witness must
/// re-hash and refuse `cas/corrupt-object` naming what the occupant NOW
/// hashes to.
#[test]
fn same_inode_rewrite_after_first_hash_is_caught_by_the_fresh_content_hash() {
    let st = SwappableStore::new("rev4-inplace");
    let pubr = st.publisher();
    let bytes = b"rev4-original-payload";
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);
    assert_eq!(bytes.len(), b"rev4-EVIL-----payload".len());

    let adversary = Arc::new(RewriteInPlace {
        path: st.object_address(bytes),
        replacement: b"rev4-EVIL-----payload",
    });
    let probed = st.publisher_with(adversary);
    let err = probed.publish_bytes("blob", bytes).unwrap_err();
    assert_eq!(err.code, "cas/corrupt-object", "{err}");
    assert_eq!(
        err.detail.get("actual").and_then(|v| v.as_str()),
        Some(sha256_hex(b"rev4-EVIL-----payload").as_str()),
        "detail: {:?}",
        err.detail
    );
}

/// Final-name replaced with a DIFFERENT same-length wrong-content file at
/// the seam: refused. On Unix this also exercises the identity leg; the
/// assertion pins the refusal itself (either guard may fire first), while
/// the dedicated unavailable-identity test below proves the CONTENT leg
/// alone suffices.
#[test]
fn final_name_replaced_with_same_length_wrong_content_refuses() {
    /// WHOLESALE replacement: unlink the verified occupant, then create a
    /// NEW inode with the same length at the same name (std::fs::write on an
    /// existing path would be an in-place rewrite — a different attack).
    struct ReplaceName(std::path::PathBuf, Vec<u8>);
    impl DedupProbe for ReplaceName {
        fn on_content_verified(&self, _hash: &str) {
            std::fs::remove_file(&self.0).unwrap();
            std::fs::write(&self.0, &self.1).unwrap();
        }
    }

    let st = SwappableStore::new("rev4-swap-name");
    let pubr = st.publisher();
    let bytes = b"rev4-swap-name-payload";
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);

    let evil = b"rev4-SWAP-NAME-EVIL!!!";
    assert_eq!(bytes.len(), evil.len());
    let adversary = Arc::new(ReplaceName(st.object_address(bytes), evil.to_vec()));
    let probed = st.publisher_with(adversary);
    let err = probed.publish_bytes("blob", bytes).unwrap_err();
    assert!(
        err.code == "cas/address-unverified" || err.code == "cas/corrupt-object",
        "{err}"
    );
}

/// With file identity UNAVAILABLE (the Windows shape), a wholesale
/// final-name replacement after the first hash must STILL fail closed on
/// the fresh-content leg alone.
///
/// EVIDENCE QUALITY (revision 5): the earlier version of this test flipped
/// a `#[cfg(test)]` library knob that integration builds compile OUT — the
/// flag did nothing there, and `std::fs::write` onto the existing path was
/// an in-place REWRITE, not a replacement. Both defects are fixed: the
/// publisher now runs with an INJECTED `IdentityPolicy` answering `None`
/// (asserted consulted via a call counter), and the adversary unlinks the
/// verified occupant before writing a NEW inode of the same length at the
/// same name.
#[test]
fn identity_unavailable_final_name_replacement_still_fails_closed_on_content() {
    use checkpoint_store::publish::{IdentityPolicy, PlatformIdentity};

    /// Policy that answers None like an identity-less platform, counting
    /// consultations so the test can PROVE it was asked (and answered None).
    struct NoneIdentity {
        calls: Arc<AtomicUsize>,
    }
    impl IdentityPolicy for NoneIdentity {
        fn witness(
            &self,
            _file: &std::fs::File,
        ) -> std::io::Result<Option<checkpoint_fs::HandleIdentity>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));

    // First publish through a NORMAL platform-identity publisher.
    let st = SwappableStore::new("rev5-no-identity");
    let pubr = st.publisher();
    let bytes = b"rev5-noid-payload-----";
    assert!(!pubr.publish_bytes("blob", bytes).unwrap().deduped);

    // Adversary: unlink the verified occupant; create a NEW inode with
    // same-length evil bytes at the same name.
    let addr = st.object_address(bytes);
    let evil: &[u8] = b"rev5-NOID-EVIL--------";
    assert_eq!(bytes.len(), evil.len());

    struct ReplaceViaUnlink(std::path::PathBuf, Vec<u8>);
    impl DedupProbe for ReplaceViaUnlink {
        fn on_content_verified(&self, _hash: &str) {
            std::fs::remove_file(&self.0).unwrap();
            std::fs::write(&self.0, &self.1).unwrap();
        }
    }

    // Reopen with BOTH injections: dedup probe AND the None identity
    // policy — through open_full, the production code path, no cfg(test).
    let probed = Publisher::open_full(
        &st.store,
        Arc::new(checkpoint_store::GetrandomSource),
        Arc::new(ReplaceViaUnlink(addr.clone(), evil.to_vec())),
        Arc::new(NoneIdentity {
            calls: calls.clone(),
        }),
    )
    .unwrap();

    let err = probed.publish_bytes("blob", bytes).unwrap_err();
    // Identity legs were skipped (policy answered None): ONLY the
    // fresh-content hash can refuse here.
    assert_eq!(err.code, "cas/corrupt-object", "{err}");
    assert_eq!(
        err.detail.get("actual").and_then(|v| v.as_str()),
        Some(sha256_hex(evil).as_str()),
        "detail: {:?}",
        err.detail
    );
    // The injected policy WAS consulted during verification (identity
    // demonstrably unavailable, not accidentally skipped).
    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "identity policy consulted {} times",
        calls.load(Ordering::SeqCst)
    );
    drop(probed);
    let _ = PlatformIdentity; // referenced in docs; keeps import honest
}
