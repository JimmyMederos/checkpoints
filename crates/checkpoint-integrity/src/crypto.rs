//! The envelope crypto primitives.
//!
//! The earlier hand-rolled decrypt-only implementation has RETIRED: every
//! production path here is carried by the established RustCrypto crates
//! admitted per `docs/DEPENDENCY_POLICY.md` (`aes-gcm`, `hkdf`,
//! `scrypt`, `getrandom`; `base64` behind [`crate::b64`]; `zeroize` and
//! `subtle` at the seal/open surface in [`crate::envelope`]). The old
//! in-crate AES/GCM/scrypt/HMAC code survives ONLY under `#[cfg(test)]`
//! (`legacy`) as an independent cross-check oracle against the crates —
//! it is compiled nowhere else and is reachable from no production path.
//!
//! Wire law:
//!
//! - constants: `aes-256-gcm`, KEY=32, SALT=16, NONCE=12, TAG=16 bytes
//! - per-entry key = HKDF-SHA256(master, salt=<raw 16 B envelope salt>,
//!   info=`checkpoint-engine/env/v<version>|<label>`, dkLen 32)
//! - AES-256-GCM with the tag length PINNED at both construction and
//!   verification — a truncated tag is structural malformation, never a
//!   reduced-strength accept (the whole reason the
//!   sizes are checked before any byte reaches the cipher);
//! - key-stretch defaults `DEFAULT_SCRYPT {N:32768, r:8, p:1}`
//!   memory far below a 512 MiB `maxmem`
//!   128·r·N·p = 32 MiB.
//!
//! Failure doctrine: every authentication failure —
//! wrong key, rotated key, tampering, replayed envelope — collapses to ONE
//! answer ([`gcm256_open`] → `None`) which the caller maps to
//! `env/authentication-failed`. They are
//! indistinguishable BY DESIGN.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use hkdf::Hkdf;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

/// AES-256 key length.
pub const KEY_BYTES: usize = 32;
/// Fresh random per-entry salt (`SALT_BYTES`,:87).
pub const SALT_BYTES: usize = 16;
/// Fresh random per-seal nonce (`NONCE_BYTES`,:88).
pub const NONCE_BYTES: usize = 12;
/// GCM tag length, PINNED.
pub const TAG_BYTES: usize = 16;

/// `DEFAULT_SCRYPT` N: `1 << 15`.
pub const DEFAULT_SCRYPT_N: u64 = 1 << 15;
/// `DEFAULT_SCRYPT` r.
pub const DEFAULT_SCRYPT_R: u32 = 8;
/// `DEFAULT_SCRYPT` p.
pub const DEFAULT_SCRYPT_P: u32 = 1;

/// HKDF-SHA256 per RFC 5869 (`hkdfSync("sha256", master, salt, info,
/// 32)`): extract with `salt`, expand with `info`.
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8], out_len: usize) -> Vec<u8> {
    assert!(out_len <= 255 * 32, "HKDF output length bound");
    let mut okm = vec![0u8; out_len];
    hkdf_into(ikm, salt, info, &mut okm);
    okm
}

pub(crate) fn derive_entry_key(
    master: &[u8],
    salt: &[u8],
    info: &[u8],
    key: &mut Zeroizing<[u8; KEY_BYTES]>,
) {
    hkdf_into(master, salt, info, key.as_mut());
}

fn hkdf_into(ikm: &[u8], salt: &[u8], info: &[u8], okm: &mut [u8]) {
    let (mut prk, hkdf) = Hkdf::<Sha256>::extract(Some(salt), ikm);
    prk.as_mut_slice().zeroize();
    hkdf.expand(info, okm).expect("HKDF output length bound");
}

/// scrypt passphrase stretch — `scryptSync(passphrase, salt, 32, {N, r, p,
/// maxmem: 512 MiB})`-equivalent. N must be a power of two
/// greater than 1. Memory use is ~128·r·N·p
/// bytes (32 MiB at the store defaults) — well inside a 512 MiB maxmem.
pub fn scrypt(passphrase: &[u8], salt: &[u8], n: u64, r: u32, p: u32, out_len: usize) -> Vec<u8> {
    assert!(
        n > 1 && n.is_power_of_two(),
        "scrypt N must be a power of two > 1"
    );
    let params = scrypt::Params::new(n.trailing_zeros() as u8, r, p, out_len)
        .expect("scrypt parameters are in range");
    let mut out = vec![0u8; out_len];
    scrypt::scrypt(passphrase, salt, &params, &mut out).expect("scrypt output length in range");
    out
}

/// OS randomness for salts/nonces — `randomBytes(SALT_BYTES)` /
/// `randomBytes(NONCE_BYTES)`. Panics if the OS
/// entropy source fails: sealing MUST NOT fall back to anything weaker.
pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    getrandom::getrandom(&mut buf)
        .unwrap_or_else(|e| panic!("OS randomness unavailable while sealing: {e}"));
    buf
}

/// AES-256-GCM seal — `createCipheriv(ALGORITHM, key, nonce,
/// {authTagLength: TAG_BYTES})` + `setAAD` + `update/final/getAuthTag`
/// Returns `(ciphertext, 16-byte tag)`; the tag
/// length is pinned by construction.
pub fn gcm256_seal(
    key: &[u8; KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; TAG_BYTES]) {
    let cipher = Aes256Gcm::new(key.into());
    let sealed = cipher
        .encrypt(
            nonce.into(),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .expect("AES-GCM encryption cannot fail for in-range inputs");
    let split = sealed.len() - TAG_BYTES;
    let mut tag = [0u8; TAG_BYTES];
    tag.copy_from_slice(&sealed[split..]);
    (sealed[..split].to_vec(), tag)
}

/// AES-256-GCM open: authenticate FIRST, then decrypt. `None` is the one
/// answer for every authentication failure (wrong key, rotated key,
/// tampering, replayed envelope) — the caller maps it to
/// `env/authentication-failed`; plaintext is never produced from an
/// unauthenticated ciphertext. The `aes-gcm` crate performs the tag check
/// in constant time internally (a constant-time comparison is pinned for the same
/// class of reason); a manual comparison is NOT needed on this path.
pub fn gcm256_open(
    key: &[u8; KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; TAG_BYTES],
) -> Option<Vec<u8>> {
    let cipher = Aes256Gcm::new(key.into());
    let mut sealed = ciphertext.to_vec();
    // Aead::decrypt expects ciphertext||tag with the SAME pinned length we
    // required of `tag` before this call — a truncated tag never reaches
    // the cipher (the callers enforce TAG_BYTES structurally).
    sealed.extend_from_slice(tag);
    cipher
        .decrypt(nonce.into(), Payload { msg: &sealed, aad })
        .ok()
}

/// Constant-time secret comparison — `sameSecret(a, b)`
/// (exported so consumers need no second crypto
/// import). Length is compared first
/// (a constant-time comparison needs equal lengths). This is the one
/// production use of `subtle` in the crate: GCM tag checks are carried by
/// the `aes-gcm` crate itself.
pub fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

// ---------------------------------------------------------------------------
// RETIRED hand-rolled implementations (kept as test-only cross-check vectors).
//
// Test-only cross-check vectors. Compiled under cfg(test) ONLY; no
// production path references any item below. Their job is to disagree with
// the crates above loudly if either side ever drifts: the RFC/NIST pins
// hold them both to the published truth, and randomized agreement tests
// hold them to each other.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn gcm_cipher_and_entry_key_zeroize_on_drop() {
    fn assert_zeroizes<T: zeroize::ZeroizeOnDrop>() {}
    assert_zeroizes::<Aes256Gcm>();
    assert_zeroizes::<Zeroizing<[u8; KEY_BYTES]>>();
}
