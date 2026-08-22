//! Base64 for the envelope wire format.
//!
//! Carried by the `base64` crate per Gate-2 ruling R-4
//! (rust-campaign/DEPENDENCY_POLICY.md); this module is the Node-semantics
//! seam, not a hand-rolled codec. Two directions with two different laws:
//!
//! - [`decode_lenient`] mirrors Node's `Buffer.from(text, "base64")` used on
//!   envelope fields: characters outside the alphabet are ignored and
//!   padding may be missing. (Node's decoder also tolerates interior `=`;
//!   this implementation stops at the first `=`. Envelope fields written by
//!   either engine are canonical base64, so the difference is reachable only
//!   on a malformed envelope — which then fails authentication either way.)
//! - [`encode_standard`] is the RFC 4648 padded encoding (`Buffer.toString(
//!   "base64")`), used when the AAD re-encodes the DECODED salt — this must
//!   be exact, it feeds authentication.

use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;

/// The crate engine behind both directions: standard alphabet; decoding
/// tolerates present-or-absent padding because [`decode_lenient`] strips
/// padding itself before handing text over.
const ENGINE: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

fn decode_char(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Node-lenient base64 decode: non-alphabet bytes are skipped, decoding
/// stops at the first `=` or when the input ends; a trailing partial group
/// of 2 or 3 sextets still yields its 1 or 2 bytes (a lone trailing sextet
/// yields nothing, as in Node).
pub fn decode_lenient(text: &str) -> Vec<u8> {
    // Keep only alphabet characters before the first `=`; everything else
    // (whitespace, junk) is skipped exactly as Node's decoder does.
    let mut chars: Vec<u8> = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        if decode_char(byte).is_some() {
            chars.push(byte);
        }
    }
    // A lone trailing sextet carries no bits (Node decodes it to nothing);
    // the crate would call that an impossible length, so drop it here.
    if chars.len() % 4 == 1 {
        chars.pop();
    }
    ENGINE
        .decode(&chars)
        .expect("alphabet-only stream of decodable length cannot fail")
}

/// RFC 4648 standard encoding with padding — the exact bytes JS
/// `Buffer.toString("base64")` produces for the AAD salt field.
pub fn encode_standard(bytes: &[u8]) -> String {
    ENGINE.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_vectors() {
        assert_eq!(encode_standard(b""), "");
        assert_eq!(encode_standard(b"f"), "Zg==");
        assert_eq!(encode_standard(b"fo"), "Zm8=");
        assert_eq!(encode_standard(b"foo"), "Zm9v");
        assert_eq!(encode_standard(b"foob"), "Zm9vYg==");
        assert_eq!(encode_standard(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_standard(b"foobar"), "Zm9vYmFy");
        // 16 bytes of 0x00 — the salt shape.
        assert_eq!(encode_standard(&[0u8; 16]), "AAAAAAAAAAAAAAAAAAAAAA==");
    }

    #[test]
    fn lenient_roundtrip_and_garbage() {
        assert_eq!(decode_lenient("Zm9vYmFy"), b"foobar");
        assert_eq!(decode_lenient("Zg=="), b"f");
        assert_eq!(decode_lenient("Zg"), b"f"); // padding optional
        assert_eq!(decode_lenient("Zm 9v\nYmFy"), b"foobar"); // whitespace skipped
        assert_eq!(decode_lenient("Zm$9v!YmFy"), b"foobar"); // junk skipped
        assert_eq!(decode_lenient(""), b"");
        assert_eq!(decode_lenient("Z"), b""); // lone sextet yields nothing
        assert_eq!(decode_lenient("Zm8=AAAA"), b"fo"); // stops at '='
    }
}
