//! Git-compatible object ids with detection of supported SHA-1 collision attacks.
//! This module is the removal boundary of `sha1dc`. A detected condition
//! refuses before exposing digest bytes, including detection during padding.
//! Detection does not restore general collision resistance to SHA-1.

use std::fmt;

use sha1dc::{Collision, Digest, Hasher};

use crate::error::{ct, Reason, Result};

/// A SHA-1 object id.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Oid(pub [u8; 20]);

/// The id of the empty blob.
pub const EMPTY_BLOB: Oid = Oid([
    0xe6, 0x9d, 0xe2, 0x9b, 0xb2, 0xd1, 0xd6, 0x43, 0x4b, 0x8b, 0x29, 0xae, 0x77, 0x5a, 0xd8, 0xc2,
    0xe4, 0x8c, 0x53, 0x91,
]);

impl Oid {
    /// Parse exactly 40 lowercase-or-uppercase hex digits.
    pub fn from_hex(s: &[u8]) -> Option<Oid> {
        if s.len() != 40 {
            return None;
        }
        let mut out = [0u8; 20];
        for (i, pair) in s.as_chunks::<2>().0.iter().enumerate() {
            out[i] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
        }
        Some(Oid(out))
    }

    /// 40 lowercase hex digits.
    pub fn to_hex(&self) -> String {
        String::from_utf8(self.hex_bytes().to_vec()).expect("hex digits are ASCII")
    }

    pub(crate) fn hex_bytes(&self) -> [u8; 40] {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0; 40];
        for (pair, byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(self.0) {
            pair[0] = DIGITS[usize::from(byte >> 4)];
            pair[1] = DIGITS[usize::from(byte & 15)];
        }
        out
    }

    pub fn is_null(&self) -> bool {
        self.0 == [0u8; 20]
    }
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = self.hex_bytes();
        f.write_str(std::str::from_utf8(&hex).expect("hex digits are ASCII"))
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({self})")
    }
}

/// SHA-1 of `data`, refusing a detected collision condition.
pub fn sha1(data: &[u8]) -> Result<[u8; 20]> {
    let mut h = checked_hasher();
    h.update(data);
    checked_output(h.finalize())
}

fn checked_hasher() -> Hasher {
    // The standard-digest Hasher always detects collisions and never changes
    // the digest. The separate mitigation API is intentionally not used.
    Hasher::new()
}

// Finalization includes padding before returning the detection result. Expose
// only Ok bytes; never extract Collision::digest or retry an unchecked backend.
fn checked_output(result: std::result::Result<Digest, Collision>) -> Result<[u8; 20]> {
    match result {
        Ok(digest) => Ok(digest.to_bytes()),
        Err(_) => ct(Reason::HashCollision, "SHA-1 collision detected"),
    }
}

/// The id git gives an object of `kind` (`"blob"`, `"commit"`, ...) holding
/// `data`.
pub fn hash_object(kind: &str, data: &[u8]) -> Result<Oid> {
    let mut h = ObjectHasher::new(kind, data.len() as u64);
    h.update(data);
    h.finish()
}

/// Streaming object hash: the header is written up front, so the length must
/// be known.
pub struct ObjectHasher {
    inner: Hasher,
}

impl ObjectHasher {
    pub fn new(kind: &str, len: u64) -> ObjectHasher {
        let mut inner = checked_hasher();
        inner.update(kind.as_bytes());
        inner.update(b" ");
        // Decimal length without a transient heap allocation. A u64 needs at
        // most twenty digits, including the zero-length object case.
        let mut digits = [0u8; 20];
        let mut start = digits.len();
        let mut remaining = len;
        loop {
            start -= 1;
            digits[start] = b'0' + (remaining % 10) as u8;
            remaining /= 10;
            if remaining == 0 {
                break;
            }
        }
        inner.update(&digits[start..]);
        inner.update(&[0u8]);
        ObjectHasher { inner }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    /// Finish including padding, refusing any detected collision condition.
    pub fn finish(self) -> Result<Oid> {
        checked_output(self.inner.finalize()).map(Oid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn sha1_known_vectors() {
        assert_eq!(
            hex(&sha1(b"").unwrap()),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex(&sha1(b"abc").unwrap()),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").unwrap()),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            hex(&sha1(&million_a).unwrap()),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
    }

    #[test]
    fn git_object_ids_match_git() {
        // `git hash-object` of the empty blob and of "hello\n".
        assert_eq!(hash_object("blob", b"").unwrap(), EMPTY_BLOB);
        assert_eq!(
            hash_object("blob", b"hello\n").unwrap().to_hex(),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        // The empty tree.
        assert_eq!(
            hash_object("tree", b"").unwrap().to_hex(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
    }

    #[test]
    fn streaming_equals_one_shot() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let mut h = ObjectHasher::new("blob", data.len() as u64);
        for chunk in data.chunks(777) {
            h.update(chunk);
        }
        assert_eq!(h.finish().unwrap(), hash_object("blob", &data).unwrap());
    }

    #[test]
    fn streaming_header_decimal_boundaries() {
        for len in [0, 1, 9, 10, 99, 100, 999, 1000, u64::MAX] {
            let expected = sha1(format!("blob {len}\0").as_bytes()).unwrap();
            assert_eq!(
                ObjectHasher::new("blob", len).finish().unwrap(),
                Oid(expected)
            );
        }
    }

    #[test]
    fn backend_collision_error_refuses_before_exposing_bytes() {
        // sha1dc has one Err result instead of sha1-checked's two detected
        // variants. Obtain its private error payload from an actual detector
        // fixture, then prove the mapper refuses without consulting a flag.
        let data = include_bytes!("../tests/data/hash-collision/sha-mbles-1.bin");
        let mut h = checked_hasher();
        h.update(data);
        let collision = h.finalize().unwrap_err();
        let err = checked_output(Err(collision)).unwrap_err();
        assert_eq!(err.reason, Reason::HashCollision);
        assert_eq!(err.reason.code(), "gitread/hash-collision");
        assert_eq!(checked_output(Ok([0x33; 20].into())).unwrap(), [0x33; 20]);
    }

    fn backend(scalar: bool) -> Hasher {
        if scalar {
            // This hidden, non-semver upstream control is test-only and
            // protected by the exact package pin. It forces compression AND
            // the UBC filter scalar; disabling std alone does not do that.
            Hasher::builder().internal_scalar_backend().build()
        } else {
            checked_hasher()
        }
    }

    fn oracle(data: &[u8]) -> [u8; 20] {
        match sha1_checked::Sha1::try_digest(data) {
            sha1_checked::CollisionResult::Ok(bytes) => bytes.into(),
            _ => panic!("ordinary compatibility input unexpectedly detected"),
        }
    }

    #[test]
    fn published_collision_inputs_refuse_including_chunked_finalization() {
        let fixtures: [&[u8]; 4] = [
            include_bytes!("../tests/data/hash-collision/sha-mbles-1.bin"),
            include_bytes!("../tests/data/hash-collision/sha-mbles-2.bin"),
            include_bytes!("../tests/data/hash-collision/shattered-1-prefix.bin"),
            include_bytes!("../tests/data/hash-collision/shattered-2-prefix.bin"),
        ];
        for data in fixtures {
            assert_eq!(sha1(data).unwrap_err().reason, Reason::HashCollision);
            assert!(sha1_checked::Sha1::try_digest(data).has_collision());
            for scalar in [false, true] {
                for chunk_size in [1, 55, 56, 63, 64, 65, 127, 640] {
                    let mut h = backend(scalar);
                    for chunk in data.chunks(chunk_size) {
                        h.update(chunk);
                    }
                    assert_eq!(
                        checked_output(h.finalize()).unwrap_err().reason,
                        Reason::HashCollision
                    );
                }
                // Every split, including empty updates, crosses all positions
                // in the actual attack data rather than just ordinary padding.
                for split in 0..=data.len() {
                    let mut h = backend(scalar);
                    h.update(&data[..split]);
                    h.update(&data[split..]);
                    assert_eq!(
                        checked_output(h.finalize()).unwrap_err().reason,
                        Reason::HashCollision
                    );
                }
            }
        }
    }

    #[test]
    fn reduced_round_fixture_is_ordinary_by_default_and_refuses_under_test_only_control() {
        let data = include_bytes!("../tests/data/hash-collision/sha1_reducedsha_coll.bin");
        assert_eq!(
            hex(&sha1(data).unwrap()),
            "a56374e1cf4c3746499bc7c0acb39498ad2ee185"
        );
        assert_eq!(sha1(data).unwrap(), oracle(data));
        for scalar in [false, true] {
            for chunk_size in [1, 55, 56, 63, 64, 65, 127, 128] {
                // These hidden non-semver settings never enter production.
                let mut builder = Hasher::builder().internal_reduced_round_collisions(true);
                if scalar {
                    builder = builder.internal_scalar_backend();
                }
                let mut h = builder.build();
                for chunk in data.chunks(chunk_size) {
                    h.update(chunk);
                }
                assert_eq!(
                    checked_output(h.finalize()).unwrap_err().reason,
                    Reason::HashCollision
                );
            }
        }
    }

    #[test]
    fn ordinary_padding_and_chunk_boundaries_preserve_known_digests() {
        // Independent Python hashlib vectors for bytes i % 251, not the checked backend.
        let cases = [
            (0, "da39a3ee5e6b4b0d3255bfef95601890afd80709"),
            (1, "5ba93c9db0cff93f52b521d7420e43f6eda2784f"),
            (55, "8ae2d46729cfe68ff927af5eec9c7d1b66d65ac2"),
            (56, "636e2ec698dac903498e648bd2f3af641d3c88cb"),
            (63, "6d942da0c4392b123528f2905c713a3ce28364bd"),
            (64, "c6138d514ffa2135bfce0ed0b8fac65669917ec7"),
            (65, "69bd728ad6e13cd76ff19751fde427b00e395746"),
            (119, "41c89d06001bab4ab78736b44efe7ce18ce6ae08"),
            (120, "d3dbd653bd8597b7475321b60a36891278e6a04a"),
            (127, "89d7312a903f65cd2b3e34a975e55dbea9033353"),
            (128, "e6434bc401f98603d7eda504790c98c67385d535"),
            (129, "3352e41cc30b40ae80108970492b21014049e625"),
            (65535, "fcdcbc0a3c69abbb021afa4a13ec39c4ad11cdb8"),
            (65536, "fefb71740a82b94a2da3bcd2fd72fc64a7fb8666"),
            (65537, "74c69f8e2c886f87f68d52d16c30e9b4790513c9"),
        ];
        for (len, expected) in cases {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            assert_eq!(hex(&sha1(&data).unwrap()), expected);
            for scalar in [false, true] {
                for chunk_size in [1, 55, 64, 65, 777] {
                    let mut h = backend(scalar);
                    for chunk in data.chunks(chunk_size) {
                        h.update(chunk);
                    }
                    assert_eq!(hex(&checked_output(h.finalize()).unwrap()), expected);
                }
            }
        }
    }

    #[test]
    fn runtime_and_scalar_match_previous_checked_backend_on_random_inputs_and_git_headers() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut lengths: Vec<usize> = (0..=257).collect();
        lengths.extend([
            511, 512, 513, 1023, 1024, 1025, 4095, 4096, 4097, 65535, 65536, 65537, 131071, 131072,
            131073,
        ]);
        lengths.extend((0..64).map(|_| (next() % 65537) as usize));
        for (case, len) in lengths.into_iter().enumerate() {
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let expected = oracle(&data);
            assert_eq!(sha1(&data).unwrap(), expected, "case {case} length {len}");
            let kind = ["blob", "tree", "commit", "tag"][case % 4];
            let mut framed = format!("{kind} {len}\0").into_bytes();
            framed.extend_from_slice(&data);
            let object_id = oracle(&framed);
            assert_eq!(hash_object(kind, &data).unwrap().0, object_id);
            let mut object = ObjectHasher::new(kind, len as u64);
            for chunk in data.chunks(777) {
                object.update(chunk);
            }
            assert_eq!(object.finish().unwrap().0, object_id);
            for scalar in [false, true] {
                for chunk_size in [1, 63, 64, 65, 4096] {
                    let mut h = backend(scalar);
                    for chunk in data.chunks(chunk_size) {
                        h.update(chunk);
                    }
                    assert_eq!(checked_output(h.finalize()).unwrap(), expected);
                }
                let mut h = backend(scalar);
                h.update(&framed);
                assert_eq!(checked_output(h.finalize()).unwrap(), object_id);
            }
        }
    }

    #[test]
    fn hex_round_trip_and_rejects() {
        let o = hash_object("blob", b"x").unwrap();
        assert_eq!(Oid::from_hex(o.to_hex().as_bytes()), Some(o));
        assert_eq!(Oid::from_hex(o.to_hex().to_uppercase().as_bytes()), Some(o));
        assert_eq!(Oid::from_hex(b"abc"), None);
        assert_eq!(Oid::from_hex(&[b'g'; 40]), None);
        assert_eq!(Oid::from_hex(&[b' '; 40]), None);
    }
}
