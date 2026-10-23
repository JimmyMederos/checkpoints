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

#[cfg(not(all(
    any(target_os = "linux", target_os = "windows", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod backend {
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
    use super::Sha256;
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
}
