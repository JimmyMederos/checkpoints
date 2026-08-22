//! Randomness and staging-name derivation for the write path.
//!
//! Convention mirror of `checkpoint-fs` (`rooted.rs::random_suffix_hex`) and
//! the JS engine's `randomBytes(8).toString("hex")` staging suffix
//! (`src/durable.mjs:42-44`): `/dev/urandom` is the primary source; a
//! time-xor-counter fallback keeps the process working where the device file
//! does not exist (the randomness only needs to make O_EXCL collisions rare,
//! not secret — exclusivity comes from the exclusive create itself).
//!
//! No dependency was added for this (lane ruling): the workspace admits
//! `getrandom` under DEPENDENCY_POLICY.md, but this lane was directed to use
//! std-only randomness. The salt base64 below is a hand-rolled standard
//! alphabet encoder over exactly 16 bytes — the fixed input shape makes a
//! second base64 implementation here a dozen lines rather than a new edge.

use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};

/// Read `n` bytes of randomness. Infallible at the call sites this crate
/// needs: `/dev/urandom` first, deterministic fallback second.
pub(crate) fn random_bytes(n: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; n];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            return bytes;
        }
    }
    // Fallback (see module docs): nanos xor a process-wide counter.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ COUNTER.fetch_add(1, Ordering::Relaxed).rotate_left(32);
    for byte in bytes.iter_mut() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *byte = (state >> 33) as u8;
    }
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A collision-free staging name, mirroring `stagingPath`
/// (`src/durable.mjs:42-44`): `<label>-<pid hex>-<16 random hex>.tmp`.
pub(crate) fn staging_name(label: &str) -> String {
    format!(
        "{label}-{:x}-{}.tmp",
        std::process::id(),
        hex(&random_bytes(8))
    )
}

/// Standard-alphabet, padded base64 (`Buffer.toString("base64")`) — used for
/// the 16-byte KDF salt of `newKdfSettings` (`src/store.mjs:69-71`).
pub(crate) fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        // RFC 4648 test vectors.
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn sixteen_random_salt_bytes_encode_to_the_pinned_length() {
        // b64(16 random bytes) is exactly 24 chars ending "==".
        let salt = base64(&random_bytes(16));
        assert_eq!(salt.len(), 24);
        assert!(salt.ends_with("=="));
    }

    #[test]
    fn staging_names_match_the_js_shape() {
        let name = staging_name("blob");
        // <label>-<pid hex>-<16 hex>.tmp
        let pid = std::process::id();
        let prefix = format!("blob-{pid:x}-");
        assert!(name.starts_with(&prefix), "{name}");
        assert!(name.ends_with(".tmp"));
        let random_part = &name[prefix.len()..name.len() - 4];
        assert_eq!(random_part.len(), 16);
        assert!(random_part.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
