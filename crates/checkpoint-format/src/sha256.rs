//! Content SHA-256 only. This seam does not choose canonical bytes, trust file
//! metadata, or change the digest used by stores. ENV crypto retains RustCrypto.

#[cfg(all(
    any(target_os = "linux", target_os = "windows", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod backend {
    #[derive(Clone)]
    pub(super) struct State(ring::digest::Context);

    impl State {
        pub(super) fn new() -> Self {
            Self(ring::digest::Context::new(&ring::digest::SHA256))
        }

        pub(super) fn update(&mut self, bytes: &[u8]) {
            self.0.update(bytes);
        }

        pub(super) fn finalize(self) -> [u8; 32] {
            let digest = self.0.finish();
            let mut result = [0; 32];
            result.copy_from_slice(digest.as_ref());
            result
        }
    }
}

// Compile the portable implementation in host tests as well, so the fallback
// gets exercised without global build flags or an unrelated cross toolchain.
#[cfg(any(
    test,
    not(all(
        any(target_os = "linux", target_os = "windows", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
))]
mod portable {
    use sha2::Digest;

    #[derive(Clone)]
    pub(super) struct State(sha2::Sha256);

    impl State {
        pub(super) fn new() -> Self {
            Self(sha2::Sha256::new())
        }

        pub(super) fn update(&mut self, bytes: &[u8]) {
            self.0.update(bytes);
        }

        pub(super) fn finalize(self) -> [u8; 32] {
            self.0.finalize().into()
        }
    }
}

#[cfg(not(all(
    any(target_os = "linux", target_os = "windows", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
use portable as backend;

/// The store's SHA-256 content digest, accepting only the bytes supplied by its
/// caller. Acceleration is selected at runtime; other platforms use RustCrypto.
#[derive(Clone)]
pub struct Sha256(backend::State);

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// Start an empty SHA-256 stream.
    pub fn new() -> Self {
        Self(backend::State::new())
    }

    /// Append exactly these bytes to the digest.
    pub fn update(&mut self, bytes: impl AsRef<[u8]>) {
        self.0.update(bytes.as_ref());
    }

    /// Finish this stream as a 32-byte SHA-256 digest.
    pub fn finalize(self) -> [u8; 32] {
        self.0.finalize()
    }

    /// SHA-256 of one contiguous input.
    pub fn digest(bytes: impl AsRef<[u8]>) -> [u8; 32] {
        let mut state = Self::new();
        state.update(bytes);
        state.finalize()
    }
}

#[cfg(test)]
mod tests {
    use super::{portable, Sha256};
    use sha2::Digest;

    #[test]
    fn content_sha256_matches_rustcrypto_at_block_and_read_boundaries() {
        let data: Vec<u8> = (0..1_048_579usize)
            .map(|i| (i.wrapping_mul(157) >> 3) as u8)
            .collect();
        for length in (0..=256).chain([65535, 65536, 65537, 1_048_577]) {
            // Deliberately unaligned, exercising a native backend's input contract.
            let bytes = &data[1..=length];
            let expected: [u8; 32] = sha2::Sha256::digest(bytes).into();
            assert_eq!(Sha256::digest(bytes), expected, "one shot, {length}");
            for chunk in [1, 55, 56, 63, 64, 65, 65536] {
                let mut state = Sha256::new();
                state.update([]);
                for part in bytes.chunks(chunk) {
                    state.update(part);
                }
                assert_eq!(state.finalize(), expected, "length {length}, chunk {chunk}");
            }
        }
    }

    #[test]
    fn portable_backend_matches_known_vectors_and_streams() {
        let vectors: &[(&[u8], &str)] = &[
            (
                b"",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                b"abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
        ];
        for (bytes, expected) in vectors {
            let mut state = portable::State::new();
            state.update(&[]);
            for chunk in bytes.chunks(7) {
                state.update(chunk);
            }
            let actual: String = state
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(&actual, expected);
        }
    }

    #[test]
    fn cloning_preserves_the_prefix_and_allows_independent_suffixes() {
        let prefix = vec![0xa5; 65537];
        let mut selected = Sha256::new();
        let mut portable = portable::State::new();
        selected.update(&prefix);
        portable.update(&prefix);
        for suffix in [
            b"suffix A".as_slice(),
            b"suffix B".as_slice(),
            b"".as_slice(),
        ] {
            let mut selected_branch = selected.clone();
            let mut portable_branch = portable.clone();
            selected_branch.update(suffix);
            portable_branch.update(suffix);
            let mut reference = sha2::Sha256::new();
            reference.update(&prefix);
            reference.update(suffix);
            let expected: [u8; 32] = reference.finalize().into();
            assert_eq!(selected_branch.finalize(), expected);
            assert_eq!(portable_branch.finalize(), expected);
        }
    }
}
