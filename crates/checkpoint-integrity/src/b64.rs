//! Base64 for the envelope wire format.
//!
//! Two directions with two different laws:
//!
//! - [`decode_lenient`] mirrors Node's `Buffer.from(text, "base64")` used on
//!   envelope fields: characters outside the alphabet are ignored and
//!   padding may be missing. (Node's decoder also tolerates interior `=`;
//!   this implementation stops at the first `=`. Envelope fields written by
//!   either engine are canonical base64, so the difference is reachable only
//!   on a malformed envelope — which then fails authentication either way.)
//! - [`encode_standard`] is the RFC 4648 padded encoding, used when the AAD
//!   re-encodes the DECODED salt (`salt.toString("base64")` in
//!   `envelope.mjs`) — this must be exact, it feeds authentication.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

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
    let mut sextets: Vec<u8> = Vec::with_capacity(text.len() * 3 / 4);
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        if let Some(value) = decode_char(byte) {
            sextets.push(value);
        }
    }
    let mut out = Vec::with_capacity(sextets.len() * 3 / 4);
    let mut chunks = sextets.chunks_exact(4);
    for group in &mut chunks {
        let n = ((group[0] as u32) << 18)
            | ((group[1] as u32) << 12)
            | ((group[2] as u32) << 6)
            | group[3] as u32;
        out.extend_from_slice(&n.to_be_bytes()[1..]);
    }
    match chunks.remainder() {
        [a, b] => {
            let n = ((*a as u32) << 18) | ((*b as u32) << 12);
            out.push(n.to_be_bytes()[1]);
        }
        [a, b, c] => {
            let n = ((*a as u32) << 18) | ((*b as u32) << 12) | ((*c as u32) << 6);
            out.extend_from_slice(&n.to_be_bytes()[1..3]);
        }
        _ => {}
    }
    out
}

/// RFC 4648 standard encoding with padding — the exact bytes JS
/// `Buffer.toString("base64")` produces for the AAD salt field.
pub fn encode_standard(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut chunks = bytes.chunks_exact(3);
    for group in &mut chunks {
        let n = ((group[0] as u32) << 16) | ((group[1] as u32) << 8) | group[2] as u32;
        for shift in [18, 12, 6, 0] {
            out.push(ALPHABET[(n >> shift) as usize & 63] as char);
        }
    }
    match chunks.remainder() {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
            out.push('=');
        }
        _ => {}
    }
    out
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
