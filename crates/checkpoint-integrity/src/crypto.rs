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
pub(crate) mod legacy {
    use sha2::Digest;

    const SHA256_BLOCK: usize = 64;

    /// HMAC-SHA256(key, msg).
    pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
        let mut key_block = [0u8; SHA256_BLOCK];
        if key.len() > SHA256_BLOCK {
            let hashed = sha2::Sha256::digest(key);
            key_block[..32].copy_from_slice(&hashed);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }
        let mut inner = [0u8; SHA256_BLOCK];
        let mut outer = [0u8; SHA256_BLOCK];
        for i in 0..SHA256_BLOCK {
            inner[i] = key_block[i] ^ 0x36;
            outer[i] = key_block[i] ^ 0x5c;
        }
        let inner_hash = {
            let mut h = sha2::Sha256::new();
            h.update(inner);
            h.update(msg);
            h.finalize()
        };
        let mut h = sha2::Sha256::new();
        h.update(outer);
        h.update(inner_hash);
        h.finalize().into()
    }

    /// HKDF-SHA256 per RFC 5869: extract with `salt`, expand with `info` to
    /// `out_len` bytes (must be ≤ 255*32).
    pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8], out_len: usize) -> Vec<u8> {
        assert!(out_len <= 255 * 32, "HKDF output length bound");
        let prk = hmac_sha256(salt, ikm);
        let mut out = Vec::with_capacity(out_len);
        let mut previous: Vec<u8> = Vec::new();
        let mut counter = 1u8;
        while out.len() < out_len {
            let mut msg = previous.clone();
            msg.extend_from_slice(info);
            msg.push(counter);
            previous = hmac_sha256(&prk, &msg).to_vec();
            out.extend_from_slice(&previous);
            counter = counter.wrapping_add(1);
        }
        out.truncate(out_len);
        out
    }

    // ---- AES-256 block encryption (FIPS-197) ------------------------------------

    const SBOX: [u8; 256] = [
        0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab,
        0x76, 0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4,
        0x72, 0xc0, 0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71,
        0xd8, 0x31, 0x15, 0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2,
        0xeb, 0x27, 0xb2, 0x75, 0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6,
        0xb3, 0x29, 0xe3, 0x2f, 0x84, 0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb,
        0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf, 0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45,
        0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8, 0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5,
        0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2, 0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44,
        0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73, 0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a,
        0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb, 0xe0, 0x32, 0x3a, 0x0a, 0x49,
        0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79, 0xe7, 0xc8, 0x37, 0x6d,
        0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08, 0xba, 0x78, 0x25,
        0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a, 0x70, 0x3e,
        0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e, 0xe1,
        0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
        0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb,
        0x16,
    ];

    const RCON: [u8; 15] = [
        0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36, 0x6c, 0xd8, 0xab, 0x4d,
    ];

    fn xtime(x: u8) -> u8 {
        (x << 1) ^ if x & 0x80 != 0 { 0x1b } else { 0x00 }
    }

    fn gmul(mut a: u8, mut b: u8) -> u8 {
        let mut product = 0u8;
        while b != 0 {
            if b & 1 != 0 {
                product ^= a;
            }
            a = xtime(a);
            b >>= 1;
        }
        product
    }

    /// An expanded AES-256 key — encryption direction only (GCM never
    /// decrypts a block; CTR mode encrypts the counter both ways).
    pub struct Aes256 {
        round_keys: [[u8; 16]; 15],
    }

    impl Aes256 {
        pub fn new(key: &[u8; 32]) -> Self {
            // FIPS-197 key expansion for Nk=8, Nr=14.
            let mut words = [[0u8; 4]; 60];
            for i in 0..8 {
                words[i] = [key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]];
            }
            for i in 8..60 {
                let mut temp = words[i - 1];
                if i % 8 == 0 {
                    temp = [
                        SBOX[temp[1] as usize] ^ RCON[i / 8],
                        SBOX[temp[2] as usize],
                        SBOX[temp[3] as usize],
                        SBOX[temp[0] as usize],
                    ];
                } else if i % 8 == 4 {
                    temp = [
                        SBOX[temp[0] as usize],
                        SBOX[temp[1] as usize],
                        SBOX[temp[2] as usize],
                        SBOX[temp[3] as usize],
                    ];
                }
                for j in 0..4 {
                    words[i][j] = words[i - 8][j] ^ temp[j];
                }
            }
            let mut round_keys = [[0u8; 16]; 15];
            for (round, rk) in round_keys.iter_mut().enumerate() {
                for j in 0..4 {
                    rk[4 * j..4 * j + 4].copy_from_slice(&words[4 * round + j]);
                }
            }
            Aes256 { round_keys }
        }

        /// FIPS-197 encryption of one 16-byte block.
        pub fn encrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
            let mut state = *block;
            add_round_key(&mut state, &self.round_keys[0]);
            for round in 1..14 {
                sub_bytes(&mut state);
                shift_rows(&mut state);
                mix_columns(&mut state);
                add_round_key(&mut state, &self.round_keys[round]);
            }
            sub_bytes(&mut state);
            shift_rows(&mut state);
            add_round_key(&mut state, &self.round_keys[14]);
            state
        }
    }

    fn add_round_key(state: &mut [u8; 16], rk: &[u8; 16]) {
        for i in 0..16 {
            state[i] ^= rk[i];
        }
    }

    fn sub_bytes(state: &mut [u8; 16]) {
        for byte in state.iter_mut() {
            *byte = SBOX[*byte as usize];
        }
    }

    fn shift_rows(state: &mut [u8; 16]) {
        // State is column-major: state[row + 4*col].
        for row in 1..4 {
            let mut tmp = [0u8; 4];
            for col in 0..4 {
                tmp[col] = state[row + 4 * ((col + row) % 4)];
            }
            for col in 0..4 {
                state[row + 4 * col] = tmp[col];
            }
        }
    }

    fn mix_columns(state: &mut [u8; 16]) {
        for col in 0..4 {
            let base = 4 * col;
            let (a0, a1, a2, a3) = (
                state[base],
                state[base + 1],
                state[base + 2],
                state[base + 3],
            );
            state[base] = gmul(a0, 2) ^ gmul(a1, 3) ^ a2 ^ a3;
            state[base + 1] = a0 ^ gmul(a1, 2) ^ gmul(a2, 3) ^ a3;
            state[base + 2] = a0 ^ a1 ^ gmul(a2, 2) ^ gmul(a3, 3);
            state[base + 3] = gmul(a0, 3) ^ a1 ^ a2 ^ gmul(a3, 2);
        }
    }

    // ---- AES-256-GCM authenticate-and-decrypt -----------------------------------

    /// GHASH field multiplication in GF(2^128) with the GCM bit convention.
    fn ghash_mul(x: &[u8; 16], y: &[u8; 16]) -> [u8; 16] {
        let mut z = [0u8; 16];
        let mut v = *y;
        for i in 0..128 {
            if (x[i / 8] >> (7 - (i % 8))) & 1 == 1 {
                for j in 0..16 {
                    z[j] ^= v[j];
                }
            }
            let carry = v[15] & 1;
            for j in (1..16).rev() {
                v[j] = (v[j] >> 1) | ((v[j - 1] & 1) << 7);
            }
            v[0] >>= 1;
            if carry == 1 {
                v[0] ^= 0xe1;
            }
        }
        z
    }

    fn ghash(h: &[u8; 16], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
        let mut y = [0u8; 16];
        let absorb = |y: &mut [u8; 16], data: &[u8]| {
            for chunk in data.chunks(16) {
                let mut block = [0u8; 16];
                block[..chunk.len()].copy_from_slice(chunk);
                for j in 0..16 {
                    y[j] ^= block[j];
                }
                *y = ghash_mul(y, h);
            }
        };
        absorb(&mut y, aad);
        absorb(&mut y, ciphertext);
        let mut lengths = [0u8; 16];
        lengths[..8].copy_from_slice(&((aad.len() as u64).wrapping_mul(8)).to_be_bytes());
        lengths[8..].copy_from_slice(&((ciphertext.len() as u64).wrapping_mul(8)).to_be_bytes());
        for j in 0..16 {
            y[j] ^= lengths[j];
        }
        ghash_mul(&y, h)
    }

    fn inc32(counter: &mut [u8; 16]) {
        let mut value = u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]);
        value = value.wrapping_add(1);
        counter[12..].copy_from_slice(&value.to_be_bytes());
    }

    fn xor_into(dst: &mut [u8], keystream: &[u8; 16]) {
        for (i, byte) in dst.iter_mut().enumerate() {
            *byte ^= keystream[i];
        }
    }

    /// AES-256-GCM open: authenticate `tag` over (`aad`, `ciphertext`) FIRST,
    /// then CTR-decrypt. `None` is the one answer for every authentication
    /// failure (wrong key, rotated key, tampering, replayed envelope) — the
    /// caller maps it to `env/authentication-failed`; the plaintext is never
    /// produced from an unauthenticated ciphertext.
    pub fn gcm256_open(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        ciphertext: &[u8],
        tag: &[u8; 16],
    ) -> Option<Vec<u8>> {
        let cipher = Aes256::new(key);
        let h = cipher.encrypt_block(&[0u8; 16]);
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(nonce);
        j0[15] = 1;
        let s = ghash(&h, aad, ciphertext);
        let mut expected_tag = cipher.encrypt_block(&j0);
        for j in 0..16 {
            expected_tag[j] ^= s[j];
        }
        // The one constant-time comparison in the file (envelope.mjs pins
        // timingSafeEqual for the same reason).
        let mut diff = 0u8;
        for j in 0..16 {
            diff |= expected_tag[j] ^ tag[j];
        }
        if diff != 0 {
            return None;
        }
        let mut plaintext = ciphertext.to_vec();
        let mut counter = j0;
        for chunk in plaintext.chunks_mut(16) {
            inc32(&mut counter);
            let keystream = cipher.encrypt_block(&counter);
            let mut ks = [0u8; 16];
            ks.copy_from_slice(&keystream);
            xor_into(chunk, &ks);
        }
        Some(plaintext)
    }

    // ---- scrypt (RFC 7914) -------------------------------------------------------

    /// scrypt passphrase stretch — the envelope's `keyFromPassphrase`
    /// (`scryptSync(pass, salt, 32, {N, r, p})`). N must be a power of two
    /// greater than 1, exactly as Node requires.
    pub fn scrypt(
        passphrase: &[u8],
        salt: &[u8],
        n: u64,
        r: u32,
        p: u32,
        out_len: usize,
    ) -> Vec<u8> {
        assert!(
            n > 1 && (n & (n - 1)) == 0,
            "scrypt N must be a power of two > 1"
        );
        let block_bytes = 128 * r as usize;
        let mut blocks = pbkdf2_hmac_sha256(passphrase, salt, 1, p as usize * block_bytes);
        for chunk in blocks.chunks_mut(block_bytes) {
            scrypt_romix(chunk, n, r);
        }
        pbkdf2_hmac_sha256(passphrase, &blocks, 1, out_len)
    }

    fn pbkdf2_hmac_sha256(pass: &[u8], salt: &[u8], iterations: u32, out_len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(out_len);
        let mut block_index = 1u32;
        while out.len() < out_len {
            let mut msg = salt.to_vec();
            msg.extend_from_slice(&block_index.to_be_bytes());
            let mut u = hmac_sha256(pass, &msg);
            let mut t = u;
            for _ in 1..iterations {
                u = hmac_sha256(pass, &u);
                for j in 0..32 {
                    t[j] ^= u[j];
                }
            }
            out.extend_from_slice(&t);
            block_index += 1;
        }
        out.truncate(out_len);
        out
    }

    fn scrypt_romix(block: &mut [u8], n: u64, r: u32) {
        let n = n as usize;
        let block_bytes = 128 * r as usize;
        let mut x = block.to_vec();
        let mut v: Vec<u8> = Vec::with_capacity(n * block_bytes);
        for _ in 0..n {
            v.extend_from_slice(&x);
            scrypt_block_mix(&mut x, r);
        }
        for _ in 0..n {
            // Integerify: little-endian first u64 of the LAST 64-byte block, mod N
            // (N a power of two, so the mask suffices).
            let tail = &x[block_bytes - 64..block_bytes - 56];
            let j = (u64::from_le_bytes(tail.try_into().expect("8 bytes")) as usize) & (n - 1);
            let vj = &v[j * block_bytes..(j + 1) * block_bytes];
            for i in 0..block_bytes {
                x[i] ^= vj[i];
            }
            scrypt_block_mix(&mut x, r);
        }
        block.copy_from_slice(&x);
    }

    fn scrypt_block_mix(input: &mut Vec<u8>, r: u32) {
        let blocks = 2 * r as usize;
        let mut x = [0u8; 64];
        x.copy_from_slice(&input[64 * (blocks - 1)..64 * blocks]);
        let mut y: Vec<[u8; 64]> = Vec::with_capacity(blocks);
        for i in 0..blocks {
            for j in 0..64 {
                x[j] ^= input[64 * i + j];
            }
            salsa20_8(&mut x);
            y.push(x);
        }
        let mut out = Vec::with_capacity(input.len());
        for i in 0..r as usize {
            out.extend_from_slice(&y[2 * i]);
        }
        for i in 0..r as usize {
            out.extend_from_slice(&y[2 * i + 1]);
        }
        *input = out;
    }

    /// Salsa20/8 core: 8 rounds (4 double rounds) over 16 little-endian words.
    fn salsa20_8(block: &mut [u8; 64]) {
        let mut x = [0u32; 16];
        for i in 0..16 {
            x[i] = u32::from_le_bytes(block[4 * i..4 * i + 4].try_into().expect("4 bytes"));
        }
        let original = x;
        for _ in 0..4 {
            // Column round.
            x[4] ^= x[0].wrapping_add(x[12]).rotate_left(7);
            x[8] ^= x[4].wrapping_add(x[0]).rotate_left(9);
            x[12] ^= x[8].wrapping_add(x[4]).rotate_left(13);
            x[0] ^= x[12].wrapping_add(x[8]).rotate_left(18);
            x[9] ^= x[5].wrapping_add(x[1]).rotate_left(7);
            x[13] ^= x[9].wrapping_add(x[5]).rotate_left(9);
            x[1] ^= x[13].wrapping_add(x[9]).rotate_left(13);
            x[5] ^= x[1].wrapping_add(x[13]).rotate_left(18);
            x[14] ^= x[10].wrapping_add(x[6]).rotate_left(7);
            x[2] ^= x[14].wrapping_add(x[10]).rotate_left(9);
            x[6] ^= x[2].wrapping_add(x[14]).rotate_left(13);
            x[10] ^= x[6].wrapping_add(x[2]).rotate_left(18);
            x[3] ^= x[15].wrapping_add(x[11]).rotate_left(7);
            x[7] ^= x[3].wrapping_add(x[15]).rotate_left(9);
            x[11] ^= x[7].wrapping_add(x[3]).rotate_left(13);
            x[15] ^= x[11].wrapping_add(x[7]).rotate_left(18);
            // Row round.
            x[1] ^= x[0].wrapping_add(x[3]).rotate_left(7);
            x[2] ^= x[1].wrapping_add(x[0]).rotate_left(9);
            x[3] ^= x[2].wrapping_add(x[1]).rotate_left(13);
            x[0] ^= x[3].wrapping_add(x[2]).rotate_left(18);
            x[6] ^= x[5].wrapping_add(x[4]).rotate_left(7);
            x[7] ^= x[6].wrapping_add(x[5]).rotate_left(9);
            x[4] ^= x[7].wrapping_add(x[6]).rotate_left(13);
            x[5] ^= x[4].wrapping_add(x[7]).rotate_left(18);
            x[11] ^= x[10].wrapping_add(x[9]).rotate_left(7);
            x[8] ^= x[11].wrapping_add(x[10]).rotate_left(9);
            x[9] ^= x[8].wrapping_add(x[11]).rotate_left(13);
            x[10] ^= x[9].wrapping_add(x[8]).rotate_left(18);
            x[12] ^= x[15].wrapping_add(x[14]).rotate_left(7);
            x[13] ^= x[12].wrapping_add(x[15]).rotate_left(9);
            x[14] ^= x[13].wrapping_add(x[12]).rotate_left(13);
            x[15] ^= x[14].wrapping_add(x[13]).rotate_left(18);
        }
        for i in 0..16 {
            let sum = x[i].wrapping_add(original[i]);
            block[4 * i..4 * i + 4].copy_from_slice(&sum.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Deterministic pseudo-randomness for cross-check inputs (LCG; NOT a
    /// randomness source for anything real — tests only).
    struct Lcg(u64);
    impl Lcg {
        fn next_byte(&mut self) -> u8 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u8
        }
        fn fill(&mut self, buf: &mut [u8]) {
            for byte in buf.iter_mut() {
                *byte = self.next_byte();
            }
        }
    }

    #[test]
    fn hmac_rfc4231_case1() {
        let key = [0x0b; 20];
        assert_eq!(
            hex(&legacy::hmac_sha256(&key, b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn hkdf_rfc5869_case1_both_implementations() {
        let ikm = [0x0b; 22];
        let salt: Vec<u8> = (0u8..=12).collect();
        let info: Vec<u8> = (0xf0u8..=0xf9).collect();
        let expected =
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865";
        // Production path (hkdf crate).
        assert_eq!(hex(&hkdf_sha256(&ikm, &salt, &info, 42)), expected);
        // Retired hand-rolled cross-check.
        assert_eq!(hex(&legacy::hkdf_sha256(&ikm, &salt, &info, 42)), expected);
    }

    #[test]
    fn hkdf_matches_legacy_on_random_material() {
        let mut rng = Lcg(0x0A11CE);
        let mut ikm = [0u8; 32];
        let mut salt = [0u8; 16];
        let mut info = [0u8; 40];
        rng.fill(&mut ikm);
        rng.fill(&mut salt);
        rng.fill(&mut info);
        assert_eq!(
            hkdf_sha256(&ikm, &salt, &info, 32),
            legacy::hkdf_sha256(&ikm, &salt, &info, 32)
        );
    }

    #[test]
    fn aes256_fips197_legacy_block() {
        let key: [u8; 32] = (0u8..=31).collect::<Vec<u8>>().try_into().unwrap();
        let pt: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let cipher = legacy::Aes256::new(&key);
        assert_eq!(
            hex(&cipher.encrypt_block(&pt)),
            "8ea2b7ca516745bfeafc49904b496089"
        );
    }

    #[test]
    fn gcm_nist_zero_vector_seal_and_both_opens() {
        // K = 0, IV = 0 (12 bytes), P = 0^128, no AAD (NIST GCM test case 13
        // / the "zero vector").
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        let plaintext = [0u8; 16];
        let expected_ct: [u8; 16] = [
            0xce, 0xa7, 0x40, 0x3d, 0x4d, 0x60, 0x6b, 0x6e, 0x07, 0x4e, 0xc5, 0xd3, 0xba, 0xf3,
            0x9d, 0x18,
        ];
        let expected_tag: [u8; 16] = [
            0xd0, 0xd1, 0xc8, 0xa7, 0x99, 0x99, 0x6b, 0xf0, 0x26, 0x5b, 0x98, 0xb5, 0xd4, 0x8a,
            0xb9, 0x19,
        ];
        // The production SEAL path reproduces the published vector exactly.
        let (ct, tag) = gcm256_seal(&key, &nonce, &[], &plaintext);
        assert_eq!(hex(&ct), hex(&expected_ct));
        assert_eq!(hex(&tag), hex(&expected_tag));
        // Both opens agree on the authentic vector...
        assert_eq!(
            gcm256_open(&key, &nonce, &[], &ct, &tag),
            Some(plaintext.to_vec())
        );
        assert_eq!(
            legacy::gcm256_open(&key, &nonce, &[], &ct, &tag),
            Some(plaintext.to_vec())
        );
        // ...and both refuse a flipped tag bit.
        let mut bad_tag = expected_tag;
        bad_tag[7] ^= 1;
        assert!(gcm256_open(&key, &nonce, &[], &ct, &bad_tag).is_none());
        assert!(legacy::gcm256_open(&key, &nonce, &[], &ct, &bad_tag).is_none());
        // Tampered ciphertext refuses on both.
        let mut bad_ct = ct.clone();
        bad_ct[0] ^= 1;
        assert!(gcm256_open(&key, &nonce, &[], &bad_ct, &tag).is_none());
        assert!(legacy::gcm256_open(&key, &nonce, &[], &bad_ct, &tag).is_none());
        // Bound AAD is authenticated too.
        assert!(gcm256_open(&key, &nonce, b"x", &ct, &tag).is_none());
    }

    #[test]
    fn gcm_empty_plaintext_both_implementations() {
        // K=0 (256-bit), IV=0, empty P, empty AAD → T = 530f8afbc74536b9a963b4f1c4cb738b
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        let empty_tag: [u8; 16] = [
            0x53, 0x0f, 0x8a, 0xfb, 0xc7, 0x45, 0x36, 0xb9, 0xa9, 0x63, 0xb4, 0xf1, 0xc4, 0xcb,
            0x73, 0x8b,
        ];
        let (ct, tag) = gcm256_seal(&key, &nonce, &[], &[]);
        assert!(ct.is_empty());
        assert_eq!(tag, empty_tag);
        assert_eq!(
            gcm256_open(&key, &nonce, &[], &ct, &empty_tag),
            Some(Vec::new())
        );
        assert_eq!(
            legacy::gcm256_open(&key, &nonce, &[], &ct, &empty_tag),
            Some(Vec::new())
        );
    }

    #[test]
    fn seal_and_legacy_open_agree_on_randomized_material() {
        let mut rng = Lcg(0x5EED_2026_0822);
        for round in 0..24u32 {
            let mut master = [0u8; KEY_BYTES];
            let mut nonce = [0u8; NONCE_BYTES];
            rng.fill(&mut master);
            rng.fill(&mut nonce);
            let aad_len = (round as usize * 7) % 40;
            let pt_len = (round as usize * 13) % 100;
            let mut aad = vec![0u8; aad_len];
            let mut plaintext = vec![0u8; pt_len];
            rng.fill(&mut aad);
            rng.fill(&mut plaintext);
            let (ciphertext, tag) = gcm256_seal(&master, &nonce, &aad, &plaintext);
            assert_eq!(
                legacy::gcm256_open(&master, &nonce, &aad, &ciphertext, &tag),
                Some(plaintext),
                "round {round}"
            );
            // One flipped bit anywhere in ciphertext or tag refuses.
            let mut flipped = ciphertext.clone();
            if flipped.is_empty() {
                // Empty ciphertext: flip the tag instead.
                let mut t = tag;
                t[0] ^= 1;
                assert!(legacy::gcm256_open(&master, &nonce, &aad, &flipped, &t).is_none());
            } else {
                let mid = flipped.len() / 2;
                flipped[mid] ^= 1;
                assert!(legacy::gcm256_open(&master, &nonce, &aad, &flipped, &tag).is_none());
            }
            let mut t = tag;
            t[15] ^= 1;
            assert!(legacy::gcm256_open(&master, &nonce, &aad, &ciphertext, &t).is_none());
        }
    }

    #[test]
    fn scrypt_rfc7914_empty_both_implementations() {
        let expected = "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906";
        assert_eq!(hex(&scrypt(b"", b"", 16, 1, 1, 64)), expected);
        assert_eq!(hex(&legacy::scrypt(b"", b"", 16, 1, 1, 64)), expected);
    }

    #[test]
    fn scrypt_rfc7914_password_both_implementations() {
        let expected = "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b3731622eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640";
        assert_eq!(
            hex(&scrypt(b"password", b"NaCl", 1024, 8, 16, 64)),
            expected
        );
        assert_eq!(
            hex(&legacy::scrypt(b"password", b"NaCl", 1024, 8, 16, 64)),
            expected
        );
    }

    #[test]
    fn scrypt_store_defaults_match_between_implementations() {
        // The DEFAULT_SCRYPT stretch (envelope.mjs:172/:187): N=32768, r=8,
        // p=1, dkLen=32. Both implementations must derive identical keys —
        // a divergence here would silently break every stored passphrase.
        let passphrase = b"a typed passphrase is not a key";
        let salt: Vec<u8> = (0u8..16).collect();
        assert_eq!(
            scrypt(
                passphrase,
                &salt,
                DEFAULT_SCRYPT_N,
                DEFAULT_SCRYPT_R,
                DEFAULT_SCRYPT_P,
                KEY_BYTES
            ),
            legacy::scrypt(
                passphrase,
                &salt,
                DEFAULT_SCRYPT_N,
                DEFAULT_SCRYPT_R,
                DEFAULT_SCRYPT_P,
                KEY_BYTES
            )
        );
    }

    #[test]
    fn same_secret_constant_time_semantics() {
        assert!(same_secret(b"", b""));
        assert!(same_secret(b"abc", b"abc"));
        assert!(!same_secret(b"abc", b"abd"));
        assert!(!same_secret(b"abc", b"ab"));
        assert!(!same_secret(b"abc", b"abcd"));
        let mut long_a = vec![0x5au8; 1024];
        let long_b = long_a.clone();
        assert!(same_secret(&long_a, &long_b));
        long_a[999] ^= 1;
        assert!(!same_secret(&long_a, &long_b));
    }
}
