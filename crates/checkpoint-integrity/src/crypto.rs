//! The envelope crypto primitives — Gate-2 ruling R-4 (2026-08-22).
//!
//! The Gate-1 hand-rolled decrypt-only implementation has RETIRED: every
//! production path here is carried by the established RustCrypto crates
//! admitted per `rust-campaign/DEPENDENCY_POLICY.md` (`aes-gcm`, `hkdf`,
//! `scrypt`, `getrandom`; `base64` behind [`crate::b64`]; `zeroize` and
//! `subtle` at the seal/open surface in [`crate::envelope`]). The old
//! in-crate AES/GCM/scrypt/HMAC code survives ONLY under `#[cfg(test)]`
//! ([`legacy`]) as an independent cross-check oracle against the crates —
//! it is compiled nowhere else and is reachable from no production path.
//!
//! Wire law (frozen oracle `packages/checkpoint-engine/src/envelope.mjs`):
//!
//! - constants: `aes-256-gcm`, KEY=32, SALT=16, NONCE=12, TAG=16 bytes
//!   (`envelope.mjs:28-36`);
//! - per-entry key = HKDF-SHA256(master, salt=<raw 16 B envelope salt>,
//!   info=`checkpoint-engine/env/v1|<captureId>|<scope>|<name>`, dkLen 32)
//!   (`envelope.mjs:59-64`);
//! - AES-256-GCM with the tag length PINNED at both construction and
//!   verification — a truncated tag is structural malformation, never a
//!   reduced-strength accept (`envelope.mjs:32-36`, the whole reason the
//!   sizes are checked before any byte reaches the cipher);
//! - key-stretch defaults `DEFAULT_SCRYPT {N:32768, r:8, p:1}`
//!   (`envelope.mjs:172`), memory far below Node's 512 MiB `maxmem`
//!   (`envelope.mjs:187`): 128·r·N·p = 32 MiB.
//!
//! Failure doctrine (unchanged from Gate 1): every authentication failure —
//! wrong key, rotated key, tampering, replayed envelope — collapses to ONE
//! answer ([`gcm256_open`] → `None`) which the caller maps to
//! `env/authentication-failed` (`envelope.mjs:131-142`). They are
//! indistinguishable BY DESIGN.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, Key, KeyInit, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;
use subtle::ConstantTimeEq;

/// AES-256 key length (`KEY_BYTES`, `envelope.mjs:29`).
pub const KEY_BYTES: usize = 32;
/// Fresh random per-entry salt (`SALT_BYTES`, `envelope.mjs:30`, :87).
pub const SALT_BYTES: usize = 16;
/// Fresh random per-seal nonce (`NONCE_BYTES`, `envelope.mjs:31`, :88).
pub const NONCE_BYTES: usize = 12;
/// GCM tag length, PINNED (`TAG_BYTES`, `envelope.mjs:36`).
pub const TAG_BYTES: usize = 16;

/// `DEFAULT_SCRYPT` N (`envelope.mjs:172`: `1 << 15`).
pub const DEFAULT_SCRYPT_N: u64 = 1 << 15;
/// `DEFAULT_SCRYPT` r.
pub const DEFAULT_SCRYPT_R: u32 = 8;
/// `DEFAULT_SCRYPT` p.
pub const DEFAULT_SCRYPT_P: u32 = 1;

/// HKDF-SHA256 per RFC 5869 (`hkdfSync("sha256", master, salt, info,
/// 32)`, `envelope.mjs:63`): extract with `salt`, expand with `info`.
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8], out_len: usize) -> Vec<u8> {
    assert!(out_len <= 255 * 32, "HKDF output length bound");
    let hkdf = Hkdf::<Sha256>::new(Some(salt), ikm);
    let mut okm = vec![0u8; out_len];
    hkdf.expand(info, &mut okm)
        .expect("out_len asserted <= 255*32");
    okm
}

/// scrypt passphrase stretch — `scryptSync(passphrase, salt, 32, {N, r, p,
/// maxmem: 512 MiB})` (`envelope.mjs:182-188`). N must be a power of two
/// greater than 1, exactly as Node requires. Memory use is ~128·r·N·p
/// bytes (32 MiB at the store defaults) — well inside Node's maxmem.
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
/// `randomBytes(NONCE_BYTES)` (`envelope.mjs:87-88`). Panics if the OS
/// entropy source fails: sealing MUST NOT fall back to anything weaker.
pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    getrandom::getrandom(&mut buf)
        .unwrap_or_else(|e| panic!("OS randomness unavailable while sealing: {e}"));
    buf
}

/// AES-256-GCM seal — `createCipheriv(ALGORITHM, key, nonce,
/// {authTagLength: TAG_BYTES})` + `setAAD` + `update/final/getAuthTag`
/// (`envelope.mjs:90-99`). Returns `(ciphertext, 16-byte tag)`; the tag
/// length is pinned by construction.
pub fn gcm256_seal(
    key: &[u8; KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; TAG_BYTES]) {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let sealed = cipher
        .encrypt(
            Nonce::from_slice(nonce),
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
/// in constant time internally (the JS pins `timingSafeEqual` for the same
/// class of reason); a manual comparison is NOT needed on this path.
pub fn gcm256_open(
    key: &[u8; KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; TAG_BYTES],
) -> Option<Vec<u8>> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let mut sealed = ciphertext.to_vec();
    // Aead::decrypt expects ciphertext||tag with the SAME pinned length we
    // required of `tag` before this call — a truncated tag never reaches
    // the cipher (the callers enforce TAG_BYTES structurally).
    sealed.extend_from_slice(tag);
    cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg: &sealed, aad })
        .ok()
}

/// Constant-time secret comparison — `sameSecret(a, b)`
/// (`envelope.mjs:201-205`, exported so consumers need no second crypto
/// import). Length is compared first exactly as the JS does
/// (`timingSafeEqual` throws on unequal lengths). This is the one
/// production use of `subtle` in the crate: GCM tag checks are carried by
/// the `aes-gcm` crate itself.
pub fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

// ---------------------------------------------------------------------------
// RETIRED Gate-1 hand-rolled implementations (R-4 mandate).
//
// Test-only cross-check vectors. Compiled under cfg(test) ONLY; no
// production path references any item below. Their job is to disagree with
// the crates above loudly if either side ever drifts: the RFC/NIST pins
// hold them both to the published truth, and randomized agreement tests
// hold them to each other.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests;
