//! Randomness and staging-name derivation for the write path.
//!
//! Convention mirror of `checkpoint-fs` (`rooted.rs::random_suffix_hex`) and
//! the JS engine's `randomBytes(8).toString("hex")` staging suffix
//! (`src/durable.mjs:42-44`).
//!
//! Entropy comes EXCLUSIVELY from the OS through the workspace's `getrandom`
//! 0.2 dependency — the capability DEPENDENCY_POLICY.md records as "not
//! self-implementable without FFI": `getrandom` IS the
//! getrandom(2)/BCryptGenRandom boundary, small, reviewed, and the accepted
//! cost of OS entropy (see its per-dep record in
//! `rust-campaign/DEPENDENCY_POLICY.md`, the same record checkpoint-integrity
//! cites for per-seal salt/nonce).
//!
//! Gate-2 wave-1 hardening REMOVAL: this module previously read `/dev/urandom`
//! with a time-xor-counter deterministic fallback. On platforms without a
//! device file (notably Windows) the fallback was ALWAYS used — including for
//! the ENV KDF SALT minted at init — defeating salt-uniqueness guarantees.
//! The fallback is gone. Entropy failure fails CLOSED with the typed refusal
//! [`entropy_unavailable`] (`random/entropy-unavailable`); there is no
//! deterministic byte path left in this module, and no call site can obtain
//! predictable bytes.
//!
//! The base64 below remains a hand-rolled standard-alphabet encoder over
//! exactly 16 bytes — the fixed input shape makes a second base64
//! implementation here a dozen lines rather than a new edge.
//!
//! # Injectable entropy seam (Gate 2 wave-1 hardening)
//!
//! [`EntropySource`] is the minimal capability every consumer needs
//! (fill a buffer, fail typed); [`GetrandomSource`] is the production
//! implementation over getrandom(2)/BCryptGenRandom. The seam exists so the
//! FAIL-CLOSED law is kill-testable: a source that cannot deliver entropy
//! must surface the typed `random/entropy-unavailable` refusal out of the
//! staging-name and KDF-salt paths — never a panic, never fallback bytes.
//! Public API signatures of `init_store`/`Publisher::open` are unchanged;
//! injection flows through [`crate::publish::Publisher::open_with_entropy`]
//! and the `_from` primitives below (default parameter pattern: production
//! always constructs [`GetrandomSource`]).

use std::sync::Arc;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use getrandom::getrandom;

/// A source of OS entropy. One method, failing CLOSED: implementations
/// return the typed refusal on unavailability and NEVER substitute
/// deterministic bytes.
pub trait EntropySource: Send + Sync {
    /// Fill `buf` with entropy or refuse typed
    /// (`random/entropy-unavailable`-class), never degrade.
    fn fill(&self, buf: &mut [u8]) -> Result<(), CheckpointError>;
}

/// The production source: OS entropy exclusively via the workspace's
/// reviewed `getrandom` dependency (see the module doc). No fallback path.
#[derive(Debug, Clone, Copy, Default)]
pub struct GetrandomSource;

impl EntropySource for GetrandomSource {
    fn fill(&self, buf: &mut [u8]) -> Result<(), CheckpointError> {
        getrandom(buf).map_err(|e| entropy_unavailable(&e))
    }
}

/// Fill `buf` from `source`.
pub fn fill_random_from(source: &dyn EntropySource, buf: &mut [u8]) -> Result<(), CheckpointError> {
    source.fill(buf)
}

/// Read `n` bytes from `source`, or the typed
/// `random/entropy-unavailable` refusal.
pub fn random_bytes_from(source: &dyn EntropySource, n: usize) -> Result<Vec<u8>, CheckpointError> {
    let mut bytes = vec![0u8; n];
    source.fill(&mut bytes)?;
    Ok(bytes)
}

/// The process default source (production). Kept behind one binding so no
/// call site grows its own constructor.
pub(crate) fn default_source() -> Arc<dyn EntropySource> {
    Arc::new(GetrandomSource)
}

/// Read `n` bytes of OS randomness, or the typed
/// `random/entropy-unavailable` refusal.
pub(crate) fn random_bytes(n: usize) -> Result<Vec<u8>, CheckpointError> {
    random_bytes_from(default_source().as_ref(), n)
}

/// The typed refusal for an unavailable OS entropy source. A refusal (not an
/// io error): the failure is not "the device was busy", it is "this process
/// cannot honestly obtain randomness, and every consumer of these bytes
/// (staging exclusivity, KDF salt uniqueness) requires them to be
/// unpredictable".
pub(crate) fn entropy_unavailable(err: &getrandom::Error) -> CheckpointError {
    refusal(
        "random/entropy-unavailable",
        format!(
            "OS entropy source unavailable ({err}); refusing to derive \
             predictable bytes for names or key-derivation salts"
        ),
        JsonObject::from([
            ("source", JsonValue::from("getrandom")),
            (
                "recover",
                JsonValue::from(
                    "run on a platform with a working OS entropy source; there is no fallback",
                ),
            ),
        ]),
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A collision-free staging name, mirroring `stagingPath`
/// (`src/durable.mjs:42-44`): `<label>-<pid hex>-<16 random hex>.tmp`.
///
/// Fallible and source-threaded: the random suffix comes from `source` —
/// OS entropy or the typed refusal. There is NO infallible wrapper: every
/// caller propagates the refusal (wave-1 hardening removed the panicking
/// `staging_name` compatibility shim along with the deterministic fallback
/// it guarded against).
pub(crate) fn try_staging_name(
    source: &dyn EntropySource,
    label: &str,
) -> Result<String, CheckpointError> {
    Ok(format!(
        "{label}-{:x}-{}.tmp",
        std::process::id(),
        hex(&random_bytes_from(source, 8)?)
    ))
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

    /// THE hardening pin: the mapped entropy refusal carries the typed code,
    /// is a Refusal (not an io error), and names the source + remedy.
    #[test]
    fn entropy_failure_maps_to_the_typed_refusal() {
        let err = entropy_unavailable(&getrandom::Error::UNSUPPORTED);
        assert_eq!(err.code, "random/entropy-unavailable");
        assert_eq!(
            err.kind,
            checkpoint_format::ErrorKind::Refusal,
            "fail-closed must be a refusal, not an io-class error"
        );
        assert!(err.message.contains("refusing to derive"));
        assert!(err.detail.contains_key("source"));
        assert!(err.detail.contains_key("recover"));
    }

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
        let salt = base64(&random_bytes(16).unwrap());
        assert_eq!(salt.len(), 24);
        assert!(salt.ends_with("=="));
    }

    /// Fresh OS entropy every call — two draws of the same length differ
    /// (256 bits colliding is no accident).
    #[test]
    fn successive_draws_of_os_entropy_differ() {
        let a = random_bytes(32).unwrap();
        let b = random_bytes(32).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn staging_names_match_the_js_shape() {
        let name = try_staging_name(&GetrandomSource, "blob").unwrap();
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
