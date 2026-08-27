#![cfg(test)]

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
