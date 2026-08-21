# checkpoint-fs spike report — root-handle abstraction and the cap-std decision

Gate 1 filesystem spike. Built against `rust-campaign/FS-THREAT-MODEL.md`
(attacker model A1–A10, containment law C1–C8, root-handle semantics R1–R5,
platform split §5, unsafe honesty §6, role budgets §8). Decides threat-model
open question **Q1 (cap-std vs rustix+windows-sys)** with evidence.

Platform: Linux 7.0.0-29-generic, x86_64, rustc 1.97.1, uid 1000. **All
Windows/macOS claims below are flagged unknowns — nothing here ran there.**

## Verdict (headline)

**Adopt the std-only `/proc/self/fd` backend as the Linux containment core;
do not adopt cap-std as the containment primitive on Linux.** cap-std is a
sound containment engine, but on this platform it adds four transitive crates
and 30k+ lines of sandbox-emulation machinery to reach guarantees the spike
reproduces in ~150 lines of dependency-free std code — while cap-std's public
API makes two threat-model requirements (terminal no-follow, directory fsync)
impossible without working around it. See "cap-std, measured" below.

**Windows remains open honestly:** `windows-sys` handle-relative opens will
genuinely require unsafe; per the honesty rule (U2) that belongs in one tiny
platform module, not in this crate. macOS has no openat2 and no O_BENEATH;
the per-component openat + O_NOFOLLOW loop (cap-std's own fallback shape) is
the honest design there — decidable when a macOS leg runs, not before.

## What was built

`RootedDir<D: DirHandle>` (src/rooted.rs): one opened directory is the
authority. All operations validate the relative path first (C5,
src/path.rs), then resolve component-by-component through opened handles
(src/backend.rs trait + two backends):

- `metadata` — lstat-style, terminal symlink never followed (C3);
- `read_dir` — enumeration, streaming-safe under concurrent mutation (R3);
- `stream_file` / `hash_file_streaming` / `read_file_bounded` — reads under
  an explicit `ByteBudget` (src/budget.rs, §8 roles: numbers CALIBRATED
  against corpus maxima by the F-6 lane, derivation in budget.rs;
  `FILES_CONTENT` 256 MiB is the shipped law);
- `ensure_dir_all`, `durable_write`, `durable_promote` — atomic
  destination-local staging + publication mirroring
  `packages/checkpoint-engine/src/durable.mjs:68-91` (stage O_EXCL beside
  the destination, write, fsync file, rename, fsync dir; `fsync: false`
  keeps atomicity only, the restore-content choice C7/R5).

Absence (ENOENT) is `Ok(None)` everywhere (C8/R3); everything else is a
typed `CheckpointError`: `fs/path-invalid`, `fs/type-mismatch`,
`fs/budget-exceeded` (detail names path/role/size/limit, modeled on
`files/file-too-large`), `fs/root-identity-changed`, or the Node errno
spelling via `checkpoint_format::CheckpointError::io` (P4).

The std backend (src/std_impl.rs) does every operation as
`openat`-equivalents through `/proc/self/fd/<fd>/<component>` — one
component per syscall, `O_NOFOLLOW|O_DIRECTORY` on subdirs,
`O_NOFOLLOW|O_NONBLOCK` on file reads (a FIFO cannot hang the open), fstat
type/size checks on the returned handle. No unsafe, no libc, no
dependencies beyond std. `#![forbid(unsafe_code)]` holds crate-wide.

## cap-std, measured (3.4.6, the resolved version)

### What it guarantees on THIS platform

- Kernel-enforced containment: strace shows
  `openat2(3, "link-in/target", {flags=O_RDONLY|..., resolve=RESOLVE_NO_MAGICLINKS|RESOLVE_BENEATH}) = 4`
  (contained symlink followed) and
  `openat2(3, "link-out/target", {...}) = -1 EXDEV`
  (escape refused by the kernel). Source:
  cap-primitives-3.4.6/src/rustix/linux/fs/open_impl.rs:91-98.
- It does NOT give no-follow-per-component by default: `RESOLVE_NO_SYMLINKS`
  is never set; contained symlinks are followed. That matches JS path
  semantics for intermediates but NOT the capture law C3 (links read as
  links) without extra work.
- Fallback: on ENOSYS/EPERM (old kernels, seccomp) it drops to a
  per-component O_NOFOLLOW emulation loop (src/fs/manually/open.rs). Not
  exercised here (openat2 present); correctness there is cap-std's most
  subtle code and least audited path.

### Where its public API falls short of the threat model

1. **Terminal no-follow is not publicly expressible.** The typed knob
   `OpenOptions::follow` is `pub(crate)`
   (cap-primitives/src/fs/open_options.rs:123); the public
   `_cap_fs_ext_follow` needs the `FollowSymlinks` enum, which cap-std does
   not re-export. The only public path is raw
   `OpenOptionsExt::custom_flags(O_NOFOLLOW)` with a hand-written ABI
   constant — at which point cap-std is providing containment but not the
   no-follow the law requires.
2. **Directory fsync is impossible through cap-std's public API.** Dir
   handles are O_PATH (cap-primitives/src/rustix/fs/dir_utils.rs:117);
   fsync on O_PATH is EBADF (asserted in tests/cap_eval.rs), and
   `open_dir(".")` stays O_PATH. R5's parent-dir fsync — a format-locked
   durability law — required reopening the pinned directory through
   `/proc/self/fd`, i.e. stepping outside cap-std to do the one thing the
   store's crash protocol depends on.
3. **Escape refusals are synthesized, not errnos.** cap-primitives
   src/fs/errors.rs:8-14 returns `io::Error::new(PermissionDenied, "a path
   led outside of the filesystem")` with NO raw OS error (measured). P4
   normalization therefore cannot key containment refusals off errno on the
   cap backend — the fs layer must classify containment itself. (Our
   `RootedDir` does, so this is absorbable, but it falsifies "cap-std gives
   normalized errors".)
4. Awkward-but-possible: rename between two Dirs ✓, symlink_metadata ✓,
   entries ✓, identity via dir_metadata ✓ — these were fine.

### Cost comparison (this machine, debug build, tests/cap_eval.rs)

| operation | absolute std path | StdDir (procfd) | CapDir (cap-std) |
|---|---|---|---|
| 9-component read, 2000 iters | 13.9 µs | 64.8 µs | 57.6 µs |
| depth 1 / 32 / 128 read | — | 74 / 221 / 669 µs | 49 / 181 / 625 µs |

cap-std is ~10–15% faster than the procfd backend (openat2 resolves a
multi-component remainder in one syscall; procfd pays one openat per
component). Both are ~4–5× the unprotected absolute-path baseline. At
store-operation scales (records are KiB; CAS reads dominate) this
difference is noise against I/O; if a hot path ever matters, the
optimization is resolving several components per procfd open where the
threat model allows, not switching libraries.

### Dependency record (per rust-campaign/DEPENDENCY_POLICY.md)

| field | cap-std 3.4.6 |
|---|---|
| why it reduces risk | Candidate for kernel-enforced containment + cross-platform Dir model; spike's job was to test that claim |
| direct / transitive | direct: cap-std; transitive: cap-primitives, rustix 1.1.4, io-lifetimes, io-extras, ambient-authority, maybe-owned, ipnet, fs-set-times, rustix-linux-procfs, once_cell, bitflags, linux-raw-sys (+ windows-sys et al. on win32) |
| license | Apache-2.0 WITH LLVM-exception (cap-std, cap-primitives, rustix family) — permissive, compatible with policy |
| unsafe usage | Extensive and load-bearing (raw syscalls, fd manipulation) — allowed for a dependency under policy, but it IS the unsafe concentration the honesty rule warns about |
| enabled features | default only |
| maintenance/security | actively maintained (Bytecode Alliance); no known open advisories at pin time; manual-fallback path is the subtle one |
| governing compatibility test | crates/checkpoint-fs/tests/{torture,cap_eval}.rs — the full hostile suite runs against both backends |
| removal boundary | the `backend::DirHandle` trait: 8 methods. Removing cap-std = delete src/cap_impl.rs + the Cargo.toml line; no other code changes (proven: the std backend passes the identical suite) |

**Recommendation: remove cap-std after Gate 1 review ratifies this report**
(the dependency policy keeps it "under evaluation"; the evaluation is now
done). Keep rustix for the future Windows/macOS platform module decision.

## What the std backend cannot deliver without unsafe / platform work

- **Nothing on Linux.** Containment, no-follow, type checks, streaming,
  enumeration, staging/rename/fsync — all delivered with `#![forbid(unsafe_code)]`.
  Dependency: `/proc/self/fd` must exist (universal on real Linux, loud
  failure at root-open if absent).
- **macOS:** no openat2; the same semantics need per-component
  openat(2)+O_NOFOLLOW, which std cannot express without `/proc` — requires
  either cap-std (its manual fallback) or a tiny unsafe/rustix module (U2).
  UNVERIFIED — no macOS leg ran.
- **Windows:** handle-relative opens, reparse-point/junction inspection
  (A5), reserved names, case folding (A6), win32 liveness probes (Q3),
  long-path policy (Q6) — all UNVERIFIED, all expected to require
  `windows-sys` + unsafe in one isolated platform module. cap-std's Windows
  backend exists but its reparse semantics were not evaluated (can't be,
  from Linux).
- **Case/Unicode folding (A6):** on Linux the four colliding names
  (README/readme, NFC/NFD café) coexist and are exactly addressed (tested).
  Windows/macOS folding behavior and the win32 case-insensitive comparison
  the threat model mandates for prove/restore are NOT covered by this spike.

## Honest incident the suite caught

A draft of the std backend used `O_NOFOLLOW = 0o100000` (actually
O_LARGEFILE). The kernel silently followed symlinks; the
intermediate-symlink escape test failed LOUDLY with the sentinel bytes in
hand. Lesson recorded in-tree: hand-written ABI constants are containment-
critical; they are now pinned both behaviorally (escape tests) and
textually against `/usr/include/asm-generic/fcntl.h`
(`open_flag_constants_match_kernel_uapi`). The same discipline applies to
any future unsafe platform module.

## Torture-suite coverage (all tempdir-based, all asserting no escape / no
panic / typed classification; both backends)

symlink final component; symlink intermediate; escaping link to `/`; `..` /
absolute / drive-relative / UNC / backslash / reserved-name / trailing-dot
inputs refused before any syscall; TOCTOU intermediate swap (68 078 reads,
0 escapes); TOCTOU final-component swap (55 333 reads, 0 escapes);
publication race vs destination-symlink swap (16 003 publishes, sentinel
byte-identical, no torn reads); enumeration under concurrent add/remove
(1 607 iterations, vanished entries answer absent); FIFO (O_NONBLOCK — no
hang), socket, directory-as-file all `fs/type-mismatch`; case + NFC/NFD
pairs exactly addressed; 255-byte name OK, 256-byte name typed
ENAMETOOLONG; 200-component × 30-char path (> PATH_MAX) works on both
backends — a handle-relative walk never sees a long string; chmod-000 dir
typed EACCES (skip-loud-if-root, euid read from /proc/self/status); renamed
root does not redirect the handle (R1/R2 witnessed identity +
revalidation); durable_write/promote mirror durable.mjs including
`fsync:false` and staging sweep; sparse 300 MiB refused in 40–257 µs from
the handle-measured size without reading or allocating (§8/B1); hash over
streamed bytes equals `sha256_hex` of content.

## Proposed public API (post-spike)

Keep `RootedDir` exactly as shaped here, with `backend` re-sealed to
private and `StdRootedDir` the only constructor on Linux. Add later, under
their own gates: `open_followed` variants ONLY where a caller proves
following is intended (capture never does), scratch-dir authority
acquisition (§4.3), and the per-platform modules. The authority types of
§4 consume `RootedDir` + its `HandleIdentity` witness; the internal
handle-witness (dev+inode) is deliberately distinct from the format-locked
persisted `root_id` string (Q7 — boundary recorded: persisted `root_id`
stays `sha256(lowercase(resolved path))`; the handle witness is an internal
revalidation token only).

## Open questions handed back

- Q1: answered for Linux (std procfd backend). Windows/macOS legs still owed.
- Q2: ANSWERED (F-6 lane, 2026-08-21): budget numbers are calibrated against
  corpus maxima × 4096 headroom with per-role derivation in src/budget.rs,
  plus the raise-only BudgetPolicy operator override; no longer PROPOSED.
- Q5 (scratch emptiness proof under race): the race harnesses here are the
  primitives (witnessed identity + revalidate + EEXIST create), but the
  protocol itself remains undesigned — Gate 1 review input.
- Q7: internal/persisted identity split recorded above; conductor ruling.
