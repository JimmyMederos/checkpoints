//! Compare an opened object with the immutable bytes whose address the caller
//! just computed. Matching content needs no second SHA computation. Both dedup
//! witness passes still read every byte from their respective held handles.

use std::io::Read;

use checkpoint_format::CheckpointError;
use checkpoint_fs::ByteBudget;
use sha2::{Digest, Sha256};

/// `None` means exact equality, including EOF. A mismatch returns the digest
/// of the bytes actually read, preserving the existing corruption detail.
/// The caller supplies a newly opened handle positioned at zero, not a path.
pub(super) fn compare_held(
    file: &mut std::fs::File,
    expected: &[u8],
    rel: &str,
) -> Result<Option<String>, CheckpointError> {
    let len = file
        .metadata()
        .map_err(|e| checkpoint_fs::error::io(e, "fstat", rel))?
        .len();
    if len > expected.len() as u64 {
        return Err(checkpoint_fs::error::budget_exceeded(
            rel,
            "cas-object",
            len,
            expected.len() as u64,
        ));
    }
    compare_stream(file, expected, rel, Sha256::new)
}

fn compare_stream(
    reader: &mut impl Read,
    expected: &[u8],
    rel: &str,
    mut new_hash: impl FnMut() -> Sha256,
) -> Result<Option<String>, CheckpointError> {
    let budget = ByteBudget {
        role: "cas-object",
        bytes: expected.len() as u64,
    };
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0usize;
    let mut mismatch: Option<Sha256> = None;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| checkpoint_fs::error::io(e, "read", rel))?;
        if n == 0 {
            break;
        }
        // Check before slicing. Even growth during the read remains bounded
        // by the exact expected size, with at most one buffer of overread.
        if n > expected.len() - total {
            return Err(checkpoint_fs::error::budget_exceeded(
                rel,
                budget.role,
                total as u64 + n as u64,
                budget.bytes,
            ));
        }
        if mismatch.is_none() && buf[..n] != expected[total..total + n] {
            let mut hash = new_hash();
            // Every previous byte was compared equal. Hash that exact prefix
            // from the immutable input, not a new read of a changing file.
            hash.update(&expected[..total]);
            mismatch = Some(hash);
        }
        if let Some(hash) = mismatch.as_mut() {
            hash.update(&buf[..n]);
        }
        total += n;
    }
    if mismatch.is_none() && total != expected.len() {
        // An equal prefix ending early is still corrupt, even at zero bytes.
        let mut hash = new_hash();
        hash.update(&expected[..total]);
        mismatch = Some(hash);
    }
    Ok(mismatch.map(|hash| {
        hash.finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn equal_content_reads_to_eof_without_constructing_a_hasher() {
        for len in [0, 1, 65535, 65536, 65537, 200000] {
            let bytes = vec![0x5a; len];
            let mut reader = Cursor::new(&bytes);
            let result = compare_stream(&mut reader, &bytes, "object", || {
                panic!("matching bytes must not be hashed again")
            })
            .unwrap();
            assert_eq!(result, None);
            assert_eq!(reader.position(), len as u64);
        }
    }

    #[test]
    fn every_mismatch_position_keeps_the_actual_digest() {
        let expected = vec![0x5a; 200000];
        for at in [0, 1, 65535, 65536, 65537, 131072, 199999] {
            let mut actual = expected.clone();
            actual[at] ^= 1;
            let result =
                compare_stream(&mut Cursor::new(&actual), &expected, "object", Sha256::new)
                    .unwrap();
            assert_eq!(result, Some(checkpoint_format::sha256_hex(&actual)));
        }
    }

    #[test]
    fn shorter_equal_prefixes_are_corrupt_and_growth_exceeds_budget() {
        let expected = vec![0x5a; 70000];
        for len in [0, 1, 65535, 65536, 69999] {
            let actual = &expected[..len];
            let result =
                compare_stream(&mut Cursor::new(actual), &expected, "object", Sha256::new).unwrap();
            assert_eq!(result, Some(checkpoint_format::sha256_hex(actual)));
        }
        let longer = vec![0x5a; expected.len() + 1];
        let err =
            compare_stream(&mut Cursor::new(longer), &expected, "object", Sha256::new).unwrap_err();
        assert_eq!(err.code, "fs/budget-exceeded");
    }

    #[test]
    fn short_reads_and_read_errors_are_not_equality() {
        struct Short<R>(R);
        impl<R: Read> Read for Short<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let len = buf.len().min(7);
                self.0.read(&mut buf[..len])
            }
        }
        let expected = vec![0x5a; 70];
        let mut actual = expected.clone();
        actual[17] ^= 1;
        let result = compare_stream(
            &mut Short(Cursor::new(&actual)),
            &expected,
            "object",
            Sha256::new,
        )
        .unwrap();
        assert_eq!(result, Some(checkpoint_format::sha256_hex(&actual)));
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("read failed"))
            }
        }
        assert!(compare_stream(&mut Broken, &expected, "object", Sha256::new).is_err());
    }
}
