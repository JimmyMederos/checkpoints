# Dependency policy — Checkpoints Rust parity rebuild

Aligned with `rust-campaign/GOVERNING-DIRECTION.md` §"Dependency policy"
(approved 2026-08-20). Where an older campaign document says "zero
dependencies", it is stale — this file is current.

**Law:**

> Dependencies must reduce risk or substantial complexity, be narrowly
> scoped, permissively licensed, pinned through the committed lockfile and
> audited ranges, and governed by compatibility tests.

**No dependency is approved merely because it appears below.** Before any
addition, record in this file (per dep):

- why it reduces risk;
- direct and transitive packages;
- licenses;
- unsafe usage;
- maintenance/security history;
- enabled features;
- the governing compatibility test;
- the removal/replacement boundary.

## Currently in use

| Crate | Why it reduces risk | Compatibility test |
|---|---|---|
| sha2 (default-features=false) | Hand-rolled SHA-256 is a bigger risk than one audited crate | byte-exact node oracle in checkpoint-format |
| windows-sys 0.59 (Windows-only) | Hand-rolled Windows FFI declarations are a bigger risk than Microsoft's maintained bindings | `crates/checkpoint-fs/tests/windows_leg.rs` — executed green on Windows NT 10.0.26200.0, rustc 1.97.1, 2026-08-20 |
| aes-gcm 0.10 (default-features=false, features `aes`,`alloc`) | Hand-rolled AES/GCM is a bigger risk than the RustCrypto AEAD; Gate-1 hand-rolled GCM retired to test-only cross-check (R-4) | `crates/checkpoint-integrity/src/crypto.rs` NIST-vector + randomized legacy-agreement tests; `crates/checkpoint-integrity/tests/crypto_seal.rs` JS-corpus opens, node-opens-Rust-envelope leg, tamper suite |
| hkdf 0.12 (default-features=false) | Same reasoning for HKDF-SHA256 (RFC 5869) | `crypto.rs::hkdf_rfc5869_case1_both_implementations`, `hkdf_matches_legacy_on_random_material`; end-to-end via `tests/crypto_seal.rs::js_corpus_envelopes_open_in_rust` |
| scrypt 0.11 (default-features=false) | Same reasoning for scrypt (RFC 7914); memory bound documented below | `crypto.rs::scrypt_rfc7914_empty/password_both_implementations`, `scrypt_store_defaults_match_between_implementations` |
| base64 0.22 (default-features=false, feature `std`) | Hand-rolled codec retired to Node-semantics seam over the crate engine | `checkpoint-integrity/src/b64.rs` unit vectors; end-to-end via both `tests/crypto_seal.rs` cross-language legs |
| getrandom 0.2 (default-features=false, feature `std`) | OS-backed randomness is not self-implementable without FFI | `envelope.rs::every_seal_gets_a_fresh_salt_and_nonce`; exercised by every seal/open in `tests/crypto_seal.rs` |
| zeroize 1.8 (resolved 1.9) | Key material scrubbed after use; not achievable in safe std reliably | compile-time usage on all master/per-entry key paths (`envelope.rs`); no direct runtime observation is possible — honesty note below |
| subtle 2.6 (default-features=false) | Reviewed constant-time comparison for the exported secret-compare seam | `crypto.rs::same_secret_constant_time_semantics`, `envelope.rs::same_secret_compares_in_constant_time_semantics` |

windows-sys per-dep record: direct edge `windows-sys 0.59.0` (already the
lockfile's version for the spike's transitive edges — no new version
introduced); transitives `windows-targets` + per-arch target crates only;
license MIT OR Apache-2.0 (verified from the vendored manifests); unsafe —
the crate IS the FFI surface, consumed only inside
`crates/checkpoint-fs/src/windows_impl.rs`, the crate's single U2 unsafe
site (`#![deny(unsafe_code)]` crate-wide, one scoped allow); features
exactly `Win32_Foundation`, `Win32_Storage_FileSystem`, `Win32_System_IO`,
`Win32_System_Kernel`, `Win32_System_Threading`, `Wdk_Foundation`,
`Wdk_Storage_FileSystem`; maintenance — Microsoft-owned, continuously
published; removal boundary — delete `windows_impl.rs` and the
`cfg(windows)` dependency block, the `DirHandle` trait is the seam.

Gate-2 ENV crypto per-dep records (R-4, 2026-08-22). All seven are
RustCrypto-family or first-tier crates, admitted together because they
carry one wire protocol; the removal seam for ALL of them is the
`checkpoint-integrity::crypto` module boundary (+ `b64` for base64):
deleting the module deletes every edge. Versions as resolved in the
committed lockfile at admission:

- **aes-gcm 0.10.3** — why: carries AES-256-GCM seal AND open with a
  pinned tag length; the audited replacement for the retired hand-rolled
  Gate-1 decrypt path. Direct edge only from checkpoint-integrity.
  Transitives: `aead 0.5.2`, `aes 0.8.4`, `cipher 0.4.4`, `ctr 0.9.2`,
  `ghash 0.5.1` (+ its `polyval`), `subtle`. License Apache-2.0 OR MIT
  (verified from the vendored manifest). Unsafe: crate itself is
  `#![deny(unsafe_code)]` with zero unsafe sites; transitive SIMD backends
  (`aes`, `polyval` clmul/pmull) contain reviewed intrinsics-only unsafe,
  unreachable on targets without those accelerations. Features exactly
  `aes` (software backend) + `alloc`. Maintenance: RustCrypto-owned,
  high-assurance project, continuous release history.
  Governing tests: `crypto.rs::gcm_nist_zero_vector_seal_and_both_opens`
  (published NIST vector pins the SEAL path byte-exactly),
  `seal_and_legacy_open_agree_on_randomized_material` (24 rounds of
  deterministic material against the retired implementation), and the
  whole hostile/cross-language suite in `tests/crypto_seal.rs`.
- **hkdf 0.12.4** — why: RFC 5869 extract-and-expand for the per-entry key
  (the wire's second binding layer). Transitive: `hmac 0.12.1` (+ shared
  `digest`). License MIT OR Apache-2.0 (vendored manifest).
  `#![forbid(unsafe_code)]`. Features: none beyond default-features=false.
  RustCrypto-owned. Governing tests: `hkdf_rfc5869_case1_both_implementations`
  (RFC vector against BOTH the crate and the retired implementation),
  end-to-end through every corpus envelope open.
- **scrypt 0.11.0** — why: passphrase stretching for human-supplied key
  material (`keyFromPassphrase` parity). Transitives: `pbkdf2 0.12.2`,
  `salsa20 0.10.2`, plus shared `sha2`. License MIT OR Apache-2.0
  (vendored manifest). Unsafe: none found in the crate's own sources
  (`#![no_std]`, pure safe code). Features: none beyond
  default-features=false. Memory law: allocates ~128·r·N·p bytes — 32 MiB
  at the store defaults {N:32768, r:8, p:1}, far under Node's 512 MiB
  maxmem ceiling (envelope.mjs:187). RustCrypto-owned. Governing tests:
  `scrypt_rfc7914_empty/password_both_implementations` (RFC 7914 vectors,
  both implementations), `scrypt_store_defaults_match_between_implementations`.
- **base64 0.22.1** — why: the envelope wire encoding; replaces the
  hand-rolled codec, which survives only as the Node-lenient semantics
  shim around the crate engine. Zero dependencies. License MIT OR
  Apache-2.0 (vendored manifest). `#![forbid(unsafe_code)]`. Feature
  exactly `std`. Actively maintained (the base64-rs project; de-facto
  standard crate with a long release history). Governing
  tests: `b64.rs::standard_vectors`, `lenient_roundtrip_and_garbage`
  (Node-semantics pins incl. lone-sextet and junk-skipping behavior);
  end-to-end through both cross-language legs of `tests/crypto_seal.rs`
  (a byte-exact divergence would fail to open JS-sealed envelopes).
- **getrandom 0.2.17** — why: OS-backed randomness for the fresh
  salt/nonce per seal; the ONE capability that cannot be honestly
  hand-implemented. Transitives: `cfg-if`, `libc` (unix), `wasi`
  (wasm32). License MIT OR Apache-2.0 (vendored manifest). Unsafe: yes —
  it IS the syscall/getrandom(2) boundary, small, reviewed, and the
  accepted cost of OS entropy. Features exactly `std`. Widely maintained
  (the RustRandom working group; used across the ecosystem). Governing tests:
  `envelope.rs::every_seal_gets_a_fresh_salt_and_nonce` plus every seal in
  `tests/crypto_seal.rs` (a broken RNG breaks the oracle legs loudly).
- **zeroize 1.8 → resolved 1.9.0** — why: master and per-entry key
  material is scrubbed on drop (`Zeroizing` wraps every master/derived
  buffer on the seal/open paths). Zero dependencies. License Apache-2.0
  OR MIT (vendored manifest). Unsafe: small scoped sites only
  (volatile-write barriers, x86/aarch64 fences) — the minimum needed to
  defeat LLVM's dead-store elimination. Features exactly `alloc`.
  RustCrypto-owned, widely deployed. Honesty note: zeroization cannot be
  observed from safe tests; this record is governed INDIRECTLY by the
  full open/seal conformance legs (a broken wrapper fails them) and by
  review, not by a dedicated runtime assertion.
- **subtle 2.6.1** — why: reviewed constant-time comparison behind the
  exported `sameSecret` parity seam (`same_secret`). The GCM tag check
  itself needs NO manual comparison (aes-gcm does it internally) — subtle
  is deliberately confined to that one seam. Zero dependencies. License
  BSD-3-Clause (vendored manifest). Unsafe: two small blocks inside the
  constant-time primitives themselves. default-features=false. Owned by
  the RustCrypto org. Governing tests:
  `crypto.rs::same_secret_constant_time_semantics`,
  `envelope.rs::same_secret_compares_in_constant_time_semantics`.
- **rustix 1.1.4 (direct checkpoint-fs edge; already resolved transitively)**
  — why: GC removal recovery requires a handle-relative atomic
  rename-without-replacement. `renameat_with(..., RENAME_NOREPLACE)` is the
  kernel primitive that closes the check-then-rename overwrite race on Unix;
  path-based emulation is not safe. Features exactly `fs`; no new resolved
  package/version and no serializer/runtime policy. License Apache-2.0 OR
  MIT. Unsafe remains inside the reviewed platform crate; checkpoint-fs stays
  unsafe-free on Unix. Governed by `removal_witness` destination-conflict,
  retained-transition, Linux tests and Windows/macOS cross-target builds.

## Under evaluation (Gate 1, evidence pending)

| Crate | Evaluation | Bounds |
|---|---|---|
| serde_json | Parser comparison lane: serde_json-parse → restricted value model vs the hand-rolled parser, judged on exact persisted compatibility, bounded resource use, diagnosable typed failures, fuzzability, maintainability (governing doc §"Parser comparison") | evaluation code in lane-owned test/bench harness only; lands in production only if the evidence says so, with the full per-dep record |
| cap-std | checkpoint-fs spike: what does its directory-handle model actually guarantee on Linux/Windows vs rustix/windows-sys (FS-THREAT-MODEL §5) | spike crate only; hostile torture suite decides |

## Candidates (NOT pre-approved; evaluated at addition)

Core: `serde` (typed non-authoritative/API structures), `serde_json` (API
JSON; possibly legacy parsing after the parser comparison),
`thiserror`.

ENV compatibility: `aes-gcm`, `hkdf`, `scrypt`, `base64`,
`getrandom` (or another OS-backed RNG), `zeroize`, `secrecy`,
`subtle` (or another reviewed constant-time comparison).

Infrastructure: a narrowly configured time implementation for exact UTC
millisecond timestamps; UUID support or a small reviewed v4 formatter over
OS randomness; `tempfile` as a RUNTIME dependency for proof scratch
directories; `clap` or a smaller typed CLI parser evaluated against the
frozen grammar; `cap-std`, `rustix`, `windows-sys` only after the
filesystem spike proves what each guarantees.

Testing/supply-chain: `proptest`, `cargo-fuzz`, `assert_cmd`,
`predicates`, `loom` (in-memory concurrency only, never filesystem crash
proof), `cargo-mutants`, `cargo-deny`, `cargo-audit`, preferably
`cargo-vet`.

## Do not add yet (without measurement or later scope)

Tokio or any async runtime; database; compression; networking; GUI
framework; broad plugin framework; logging/telemetry stack; ubiquitous
Rayon parallelism; **any serializer allowed to choose hash-authoritative
bytes implicitly**.

## Standing rules

- **Canonical serialization is never delegated.** The canonical writer in
  checkpoint-format is the only producer of identity-participating bytes,
  whatever parser feeds it.
- Parser comparison lane (per governing doc): current restricted parser vs
  serde_json-into-restricted-model, judged on the full node oracle + golden
  + hostile corpus, complexity, panic surface, memory, valid-store
  acceptance, maintenance. Must accept every valid v1 store — the
  lone-surrogate, depth-512, and invalid-UTF-8 questions are blockers with
  required fixtures, not assumptions.
