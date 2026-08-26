//! THE LIVE WRITE AUTHORITY — acquisition of live-tree mutation power,
//! owned here beside the effect engine it feeds (Gate-4 re-review round 6,
//! F1: the capability wall must be structural).
//!
//! Why this lives in checkpoint-reconcile: the constructive engine's door is
//! now reachable ONLY as an inherent method on the two authority types in
//! THIS crate ([`crate::materialize::ScratchMaterializeAuthority`] and this
//! type). There is no public trait to implement, no seal marker to forge,
//! and no function accepting a bare `RootedDir` — an external crate cannot
//! even EXPRESS a bypass, let alone compile one (the compile-fail boundary
//! test in tests/seal_boundary_compile_fail.rs proves exactly that, every
//! build).
//!
//! The law that mints this token has never changed and cannot be evaded by
//! naming: a PREVIOUSLY ACQUIRED rooted handle plus the path it was opened
//! from must agree on a witnessed filesystem identity (device+inode on
//! Unix; volume serial + file index through the SAME win32 backend witness
//! on Windows). Remaining targets fail closed. Read-side APIs never hold
//! rooted handles, so they can never manufacture the token.

use checkpoint_fs::backend::HandleIdentity;
use checkpoint_fs::PlatformRootedDir;
use std::path::{Path, PathBuf};

pub struct LiveWriteAuthority {
    root_real: PathBuf,
    /// The witnessed identity at acquisition. Re-witnessed by destructive
    /// callers before every phase (`revalidate_binding`); carried here so
    /// verification can never be skipped.
    #[allow(dead_code)]
    identity: HandleIdentity,
    /// The OWNED witnessed handle — the only route to mutation.
    rooted: PlatformRootedDir,
}

impl LiveWriteAuthority {
    /// Mint the token FROM an already-witnessed rooted handle. The claimed
    /// path must canonicalize to a directory whose witnessed identity
    /// matches the handle's own.
    pub fn from_rooted(rooted: PlatformRootedDir, claimed_root: &Path) -> std::io::Result<Self> {
        let identity = rooted.identity();
        let root_real = std::fs::canonicalize(claimed_root)?;
        #[cfg_attr(not(unix), allow(unused_variables))]
        // windows re-witnesses via its backend; others fail closed
        let meta = std::fs::metadata(&root_real)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.dev() != identity.device || meta.ino() != identity.inode {
                return Err(std::io::Error::other(
                    "live-tree authority: claimed root does not match the rooted handle's witnessed identity",
                ));
            }
        }
        #[cfg(windows)]
        {
            // THE WINDOWS IDENTITY LEG: re-open the CLAIMED path through the
            // same win32 backend and compare its GetFileInformationByHandle
            // witness (volume serial + file index) against the held handle's
            // (std's by-handle accessors are still unstable — this runs
            // through the ONE unsafe surface checkpoint-fs already owns).
            use checkpoint_fs::backend::DirHandle;
            let claimed = checkpoint_fs::backend::windows_impl::WinDir::open_root(&root_real)?;
            let claimed_identity = claimed.identity()?;
            if claimed_identity.device != identity.device
                || claimed_identity.inode != identity.inode
            {
                return Err(std::io::Error::other(
                    "live-tree authority: claimed root does not match the rooted handle's witnessed identity",
                ));
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            // FAIL CLOSED on remaining targets (macOS until its certified
            // backend lands): no witnessed comparison, no token.
            let _ = (meta, identity);
            return Err(std::io::Error::other(
                "live-tree authority: root identity verification is unimplemented on this platform; refusing to mint (fail closed)",
            ));
        }
        Ok(LiveWriteAuthority {
            root_real,
            identity,
            rooted,
        })
    }

    /// Re-witness the root binding: the named path must STILL resolve to the
    /// directory witnessed at acquisition. Destructive phases call this
    /// before every step.
    pub fn revalidate_binding(&self) -> Result<(), checkpoint_format::CheckpointError> {
        self.rooted.revalidate_binding()
    }

    /// The witnessed identity as a stable string for intent records.
    pub fn identity_summary(&self) -> String {
        let id = self.rooted.identity();
        format!("{}:{}", id.device, id.inode)
    }

    pub fn root_real(&self) -> &Path {
        &self.root_real
    }

    /// The owned handle. Reachable only BY HOLDERS OF THIS TOKEN — anyone
    /// who already passed `from_rooted`'s proof — so handing it out grants
    /// no new capability. Readers outside never mint the token itself.
    pub fn rooted(&self) -> &PlatformRootedDir {
        &self.rooted
    }

    /// THE EFFECT DOOR (the one public way to publish anything): applies one
    /// constructive effect through THE shared engine against this
    /// authority's own witnessed handle. No equivalent entry exists for a
    /// bare handle; see the module docs.
    ///
    /// Engine options are fixed to the consolidated defaults (256 MiB cap,
    /// platform mode observability) — knobs would be policy the caller
    /// shouldn't control on the live path.
    pub fn apply_constructive<S: ?Sized + super::engine::BlobSource>(
        &self,
        source: &S,
        effect: &super::engine::MaterializeEffect,
    ) -> Result<super::engine::EngineOutcome, super::engine::EngineFailure> {
        super::engine::apply_effect_internal(
            &self.rooted,
            "",
            source,
            &super::engine::CoreOptions::default(),
            effect,
        )
    }
}
