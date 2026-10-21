# Dependency policy

Checkpoints keeps its dependency list short on purpose. The tool's job is to
hold the only copy of someone's work and to delete files on request, so every
line of third-party code is code that can lose data or leak a key. The original
JavaScript implementation was zero-dependency; this workspace keeps that
discipline wherever it can, and records a reason wherever it cannot.

**The rule:**

> A dependency must reduce risk or substantial complexity, be narrowly scoped,
> be permissively licensed, be pinned by the committed lockfile, and be governed
> by a compatibility test.

Being listed below does not pre-approve anything. Before adding a dependency,
add a record here containing:

- why it reduces risk (what we would otherwise write by hand, and why that is
  worse);
- direct and transitive packages, and their licences;
- unsafe usage, in the crate and in its dependencies;
- maintenance and security history;
- the enabled features (always `default-features = false` unless a default is
  needed);
- the governing test: the test that fails if the crate misbehaves;
- the removal boundary: the one module or seam whose deletion removes the
  dependency.

Also: workspace-level versions live in the root `Cargo.toml`
`[workspace.dependencies]`; `Cargo.lock` is committed; internal crates depend on
each other by path only. Licence and advisory scanning (`cargo deny`,
`cargo audit`) is not yet part of CI; adding it is welcome and does not need a
record here.

## In production

| Crate | Why it reduces risk | Governing test |
|---|---|---|
| `sha2` 0.10 (no default features) | Hand-rolled SHA-256 is a bigger risk than one audited crate. Used by every content address. | `checkpoint-format/src/canonical.rs :: sha256_hex_matches_known_vector`; `checkpoint-format/tests/oracle.rs` (byte-exact against the original engine, when available) |
| `windows-sys` 0.59 (Windows only) | Hand-rolled Win32 declarations are a bigger risk than Microsoft's maintained bindings. | `checkpoint-fs/tests/windows_leg.rs` (run on Windows only) |
| `rustix` 1.1 (Unix only, feature `fs`) | `renameat2(RENAME_NOREPLACE)` and `openat2(RESOLVE_NO_XDEV)` are the kernel primitives that close the check-then-rename overwrite race and the mount-crossing race; path-based emulation is not safe. | `checkpoint-fs/tests/removal_witness.rs`, `checkpoint-fs/src/rooted/tests.rs :: inner_bind_mount_is_refused_by_the_kernel`, `checkpoint-cli/tests/ws_reclaim_mounts.rs` |
| `aes-gcm` 0.10 (features `aes`, `alloc`) | Hand-rolled AES-GCM is a bigger risk than the RustCrypto AEAD. | `checkpoint-integrity/src/crypto/tests.rs :: gcm_nist_zero_vector_seal_and_both_opens`, `seal_and_legacy_open_agree_on_randomized_material`; `checkpoint-integrity/tests/crypto_seal.rs` |
| `hkdf` 0.12 | Same reasoning for HKDF-SHA256 (RFC 5869). | `crypto/tests.rs :: hkdf_rfc5869_case1_both_implementations`, `hkdf_matches_legacy_on_random_material` |
| `scrypt` 0.11 | Same reasoning for scrypt (RFC 7914). | `crypto/tests.rs :: scrypt_rfc7914_empty_both_implementations`, `scrypt_rfc7914_password_both_implementations`, `scrypt_store_defaults_match_between_implementations` |
| `base64` 0.22 (feature `std`) | The envelope wire encoding; a thin compatibility shim sits over the crate's engine. | `checkpoint-integrity/src/b64.rs` unit tests; both directions of `crypto_seal.rs` |
| `getrandom` 0.2 (feature `std`) | OS randomness cannot honestly be self-implemented without FFI. Used for envelope salts and nonces, staging-name suffixes and the KDF salt. Failure is typed and fails closed: there is no deterministic fallback. | `checkpoint-integrity/src/envelope/tests.rs :: every_seal_gets_a_fresh_salt_and_nonce`; `checkpoint-store/tests/entropy_seam.rs :: failing_entropy_refuses_the_kdf_salt_draw_typed` |
| `zeroize` 1.x (feature `alloc`) | Key material is scrubbed on drop; not reliably achievable in safe std. | Indirect only: see the note below. |
| `subtle` 2.6 | Reviewed constant-time comparison for the one exported secret-compare seam. | `crypto/tests.rs :: same_secret_constant_time_semantics`; `envelope/tests.rs :: same_secret_compares_in_constant_time_semantics` |
| `cap-std` 3 (Linux) | **Not used by any production path.** A second, independent containment backend that the containment tests compare the production backend against. It is compiled on Linux because the comparison module lives in `checkpoint-fs`; moving it behind a dev-only feature is a welcome cleanup. | `checkpoint-fs/tests/cap_eval.rs` |

Locked versions at the time of writing: sha2 0.10.9, aes-gcm 0.10.3, hkdf
0.12.4, scrypt 0.11.0, base64 0.22.1, getrandom 0.2.17, zeroize 1.9.0, subtle
2.6.1, rustix 1.1.4, windows-sys 0.59.0, cap-std 3.4.6. All are MIT or Apache-2.0
(subtle: BSD-3-Clause).

### Per-dependency notes

**The ENV crypto set** (`aes-gcm`, `hkdf`, `scrypt`, `base64`, `getrandom`,
`zeroize`, `subtle`) is admitted together because the pieces carry one wire
protocol: the sealed-value envelope that protects ENV capture. The removal
seam for all of them is the `checkpoint-integrity::crypto` module (plus `b64`
for base64); deleting that module deletes every one of these edges. A hand-rolled
implementation of each primitive is kept **in tests only**, as an independent
cross-check against the crate (the "legacy" implementations in the test names).

- `aes-gcm`: carries seal and open with a pinned tag length. Transitives: `aead`,
  `aes`, `cipher`, `ctr`, `ghash` (and `polyval`), `subtle`. The crate itself
  forbids unsafe; the SIMD backends of `aes` and `polyval` contain reviewed
  intrinsics-only unsafe, unreachable on targets without those accelerations.
  RustCrypto-owned.
- `hkdf`: the per-entry key derivation. Transitives: `hmac` and the shared
  `digest`. Forbids unsafe.
- `scrypt`: passphrase stretching for human-supplied key material. Transitives:
  `pbkdf2`, `salsa20`, and the shared `sha2`. No unsafe in its own sources. It
  allocates about 128 * r * N * p bytes, which is 32 MiB at the store defaults
  (N = 32768, r = 8, p = 1).
- `base64`: no dependencies; forbids unsafe.
- `getrandom`: the unsafe is the syscall boundary itself (`getrandom(2)`), small
  and widely reviewed. Transitives: `cfg-if`, `libc` (Unix).
- `zeroize`: small scoped unsafe (volatile writes and fences) to defeat
  dead-store elimination. **Honesty note:** zeroization cannot be observed from
  safe tests, so this dependency is governed indirectly, by the full seal and
  open tests (a broken wrapper would fail them) and by review, not by a runtime
  assertion.
- `subtle`: confined to one seam; the GCM tag check itself needs no manual
  comparison because `aes-gcm` does it internally. Two small unsafe blocks inside
  the constant-time primitives.

**`windows-sys`** is the FFI surface itself. It is consumed only inside
`checkpoint-fs/src/windows_impl.rs`, which is the crate's single scoped-unsafe
module ([`FS-THREAT-MODEL.md`](FS-THREAT-MODEL.md) §6). Features: exactly
`Win32_Foundation`, `Win32_Storage_FileSystem`, `Win32_System_IO`,
`Win32_System_Kernel`, `Win32_System_Threading`, `Wdk_Foundation`,
`Wdk_Storage_FileSystem`. Transitives: `windows-targets` and the per-architecture
target crates. Microsoft-owned and continuously published. Removal boundary:
delete `windows_impl.rs` and the `cfg(windows)` dependency block; the
`DirHandle` trait is the seam.

**`rustix`** is direct only in `checkpoint-fs` (it was already in the lockfile
transitively). Features `fs` and `process`: `process` is for the effective user id
that the CLI uses to find the account's home directory in the passwd database
(store discovery must not trust `$HOME` alone; see `docs/CLI.md`). It adds no
new package. `checkpoint-fs` stays unsafe-free on Unix.

**`cap-std`** was evaluated as the Linux containment backend and rejected for
production. It is a sound containment engine, but it adds four transitive crates
and tens of thousands of lines of sandbox emulation to reach guarantees that
about 150 lines of dependency-free std code reproduce, and its public API makes
two requirements impossible without working around it: terminal no-follow and
directory fsync. Measurements and the comparison tests are in
`checkpoint-fs/tests/cap_eval.rs`.

### Test-only dependencies

| Crate | Where | Why |
|---|---|---|
| `serde_json` 1 (features `std`, `unbounded_depth`) and `serde` 1 | `checkpoint-format` dev-dependencies, `tests/parser_comparison/` | A second JSON parser for the parser comparison harness (below). `serde` appears only to name the `Deserialize` trait. Nothing in `src/` uses either. |

**Parser decision.** The production parser is hand-written (`checkpoint-format/src/parse.rs`)
and `serde_json` was evaluated as a replacement. Both were run over the same
corpora (45 oracle cases, 118 golden-store files, 141 generated hostile inputs)
and accepted and refused identically, with the same typed codes. The hand-written
parser stays because it needs no dependency, owns the depth law (an explicit heap
stack, so deep input refuses instead of overflowing; `serde_json`'s recursion
limit is fixed at compile time and can only be disabled), produces diagnosable
typed failures with path details, and uses less peak memory on the shapes that
matter (large objects and arrays). The comparison stays reproducible as tests:
`checkpoint-format/tests/parser_comparison/main.rs` (`agree_on_node_oracle_battery`,
`agree_on_lane_c_fixtures`, `agree_on_hostile_corpus`,
`fixture_records_verify_identically_under_both`, and the `blocker_*` tests for
lone surrogates, depth and invalid UTF-8).

## Candidates (not approved; evaluated at addition)

- Typed API structures: `serde`, `serde_json`, `thiserror`.
- A narrowly configured time implementation for exact UTC millisecond timestamps.
- `tempfile` as a runtime dependency for proof scratch directories.
- `clap` or a smaller typed CLI parser, judged against the existing grammar
  (the current parser is hand-written and tested to the byte).
- Testing and supply chain: `proptest`, `cargo-fuzz`, `assert_cmd`, `loom`
  (in-memory concurrency only, never filesystem crash proof), `cargo-mutants`,
  `cargo-deny`, `cargo-audit`, `cargo-vet`.

## Not without measurement or a clear need

An async runtime, a database, networking, a GUI framework, a plugin framework, a
logging or telemetry stack, ubiquitous data-parallel libraries, compression
(a codec byte is reserved in the pack format), and **any serializer that is
allowed to choose hash-authoritative bytes implicitly**.

## Standing rules

- **Canonical serialisation is never delegated.** The canonical writer in
  `checkpoint-format` is the only producer of identity-participating bytes,
  whatever parser feeds it. A change here is a format change
  ([`STORE-FORMAT.md`](STORE-FORMAT.md) §4).
- **Unsafe is accounted for.** Workspace crates are `#![forbid(unsafe_code)]`
  except `checkpoint-fs`, which is `deny` with one scoped exception
  ([`FS-THREAT-MODEL.md`](FS-THREAT-MODEL.md) §6). Unsafe in a third-party
  dependency is recorded in that dependency's note above.
- **A new parser must accept every valid store.** The lone-surrogate, depth and
  invalid-UTF-8 behaviours are blockers with required fixtures, not assumptions
  (`STORE-FORMAT.md` §8).
