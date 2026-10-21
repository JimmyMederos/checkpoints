//! checkpoint-fs — rooted filesystem authority.
//!
//! Built against `docs/FS-THREAT-MODEL.md` (Gate 0d). Ordinary code
//! in this workspace is unsafe-free (§6 U1); where direct OS integration
//! genuinely requires unsafe (U2/U3 — the Windows backend is the expected
//! case), it is isolated in ONE platform module. The enforceable shape of
//! that rule: this crate is `#![deny(unsafe_code)]` everywhere, with a
//! single `#[allow(unsafe_code)]` scoped to `backend::windows_impl` and
//! documented there. `deny` + a targeted module `allow` is used because a
//! crate-level `forbid` cannot be scoped — on Linux (where the module is
//! cfg'd out) the effective rule is still "no unsafe anywhere".
//!
//! What this spike proves (see `SPIKE-REPORT.md` for the evidence):
//!
//! - [`RootedDir`]: one opened directory is the authority; all operations
//!   are component-by-component relative to opened handles (C2/R1), with
//!   no-follow on every component (C3), type checks on the handle (C4),
//!   path validation before any syscall (C5), absent-as-an-answer error
//!   normalization (C8), and atomic destination-local publication with
//!   file-fsync + rename + dir-fsync (C7/R5, mirroring
//!   `packages/checkpoint-engine/src/durable.mjs`). Link and mode effects
//!   ([`RootedDir::create_symlink`], [`RootedDir::chmod`]) follow the same
//!   no-follow discipline end to end (R-3).
//! - [`ByteBudget`]: role-specific streaming budgets (§8); reads stream and
//!   refuse oversized input from the handle's measured size before reading.
//! - The containment core exists behind [`backend::DirHandle`] per platform:
//!   std-only via `/proc/self/fd` (Linux, zero unsafe), cap-std as the
//!   spike's evaluated comparison backend (Linux-only), and `windows-sys`
//!   handle-relative `NtCreateFile` opens (Windows; the U2 unsafe module).
#![deny(unsafe_code)]

pub mod account;
pub mod backend;
pub mod budget;
pub mod error;
pub mod mounts;
pub mod path;
pub mod rooted;

pub use backend::{DirEntryInfo, EntryKind, EntryMeta, HandleIdentity, SpecialKind, StatFacts};
pub use budget::ByteBudget;
pub use path::{
    lexical_resolve, relative_posix_prefix, validate_child_name, validate_rel_path,
    MAX_PATH_COMPONENTS,
};
pub use rooted::{
    ContentExpectation, FileObservation, PublishOptions, PublishOutcome, RemovalWitness, RootedDir,
    StagedPublication, StagedRemoval, StreamOutcome, SymlinkOutcome, MODE_MASK,
};

/// The std-only `/proc/self/fd` backend — Linux, no unsafe, no libc.
#[cfg(target_os = "linux")]
pub type StdRootedDir = RootedDir<backend::std_impl::StdDir>;

/// The cap-std backend (under evaluation — Linux-only comparison backend).
#[cfg(target_os = "linux")]
pub type CapRootedDir = RootedDir<backend::cap_impl::CapDir>;

/// The Windows process probe (`OpenProcess` / `GetProcessTimes`), for the
/// store lock's liveness check; it lives in the one scoped-unsafe module.
#[cfg(windows)]
pub use backend::windows_impl::{process_probe as windows_process_probe, ProcessProbe};

/// The Windows handle-relative backend (`windows-sys`; the U2 unsafe module).
#[cfg(windows)]
pub type WinRootedDir = RootedDir<backend::windows_impl::WinDir>;

/// THE SELECTED PRODUCTION ROOT for this platform (Gate 2 exit compile
/// subgate): every downstream crate holds THIS alias, so the workspace
/// compiles on all three OS targets while runtime authority stays platform-
/// honest.
///
/// - linux: the std `/proc/self/fd` openat backend ([`StdRootedDir`])
/// - windows: the Win32 no-reparse handle backend (`WinRootedDir`)
/// - other unix (macOS): the fail-closed fallback — compiles everywhere,
///   refuses every operation at runtime with `fs/platform-unavailable`
///   until a certified backend lands (Gate 6 evidence, never an assumption).
#[cfg(target_os = "linux")]
pub type PlatformRootedDir = StdRootedDir;
#[cfg(windows)]
pub type PlatformRootedDir = WinRootedDir;
#[cfg(not(any(target_os = "linux", windows)))]
pub type PlatformRootedDir = RootedDir<backend::unavailable_impl::UnavailableDir>;

/// The selected inner `DirHandle` backend type (for generic authorities
/// parameterized on the backend itself rather than the rooted wrapper).
#[cfg(target_os = "linux")]
pub type PlatformDir = backend::std_impl::StdDir;
#[cfg(windows)]
pub type PlatformDir = backend::windows_impl::WinDir;
#[cfg(not(any(target_os = "linux", windows)))]
pub type PlatformDir = backend::unavailable_impl::UnavailableDir;
