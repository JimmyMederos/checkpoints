use std::ffi::OsStr;
use std::io::{self, Write};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::backend::DirHandle;
use crate::error::io as io_err;
use crate::path::validate_rel_path;

use super::{staging_name, PublishOptions, RootedDir, StagedPublication};
#[cfg(target_os = "linux")]
use crate::rooted::{PublicationStaging, StagingParent};

impl<D: DirHandle> RootedDir<D> {
    /// Stage bytes for a LATER cross-directory promotion, holding authority
    /// continuously until [`StagedPublication::promote`] or
    /// [`StagedPublication::discard`] — the tmp/-based lifecycle
    /// `BlobStore.putBytes` runs, which
    /// [`Self::durable_write`]'s destination-local staging cannot spell:
    /// its rename is within ONE directory, while the CAS protocol stages in
    /// `<root>/tmp/` and promotes into `objects/<hh>/`.
    ///
    /// Authority argument of every step:
    ///
    /// - **binding witness (R2)**: the root's name binding is revalidated
    ///   before anything is created — a store root swapped after open
    ///   refuses typed instead of staging into a ghost tree.
    /// - **tmp acquisition (C2/C3)**: `tmp_rel` is validated (C5), created
    ///   if absent ([`Self::ensure_dir_all`]), then RE-DERIVED as a child
    ///   root through the root handle — every component opened no-follow,
    ///   so a `<root>/tmp` replaced by a symlink (to anywhere) fails typed
    ///   `fs/type-mismatch` BEFORE the create; staging never follows it.
    /// - **a) exclusive create**: [`DirHandle::create_staging`] —
    ///   O_CREAT|O_EXCL|O_NOFOLLOW relative to the PINNED tmp handle; a
    ///   link planted at the staging name fails rather than being written
    ///   through.
    /// - **b) staged-file fsync**: on the staging fd itself, while the
    ///   bytes are still private to tmp/ (skipped
    ///   under `PublishOptions::ATOMIC_ONLY`, R5).
    /// - **f) failure sweep**: any post-create failure unlinks the staging
    ///   name THROUGH THE PINNED TMP HANDLE before returning; the returned
    ///   holder's [`Drop`](StagedPublication) keeps that guarantee for
    ///   every later failure path, including panics.
    pub fn stage_publication(
        &self,
        tmp_rel: &str,
        label: &str,
        bytes: &[u8],
        options: PublishOptions,
    ) -> Result<StagedPublication<'_, D>, CheckpointError> {
        let staging = staging_name(label)?;
        self.stage_named_publication(tmp_rel, &staging, bytes, options)
    }

    /// [`Self::stage_publication`] with a CALLER-SUPPLIED staging name —
    /// for authorities whose layer owns the staging-name vocabulary (the
    /// store mints `<label>-<pid>-<entropy>.tmp` names itself). The name
    /// must be a single validated component (C5); exclusivity still comes
    /// from the exclusive create, so a colliding name fails EEXIST-shaped
    /// rather than clobbering.
    pub fn stage_named_publication(
        &self,
        tmp_rel: &str,
        staging: &str,
        bytes: &[u8],
        options: PublishOptions,
    ) -> Result<StagedPublication<'_, D>, CheckpointError> {
        #[cfg(target_os = "linux")]
        {
            let components = validate_rel_path(tmp_rel)?;
            validate_staging_name(staging)?;
            self.open_publication_staging_inner(tmp_rel, &components)?
                .stage_validated(staging, bytes, options)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let components = validate_rel_path(tmp_rel)?;
            validate_staging_name(staging)?;
            self.revalidate_binding()?;
            self.ensure_dir_all(tmp_rel)?;
            let tmp_dir = self
                .walk(&components, tmp_rel)?
                .ok_or_else(|| staging_parent_absent(tmp_rel))?;
            let staged_file = stage_file(&tmp_dir, tmp_rel, staging, bytes, options)?;
            Ok(StagedPublication {
                root: self,
                tmp_dir,
                #[cfg(target_os = "macos")]
                tmp_rel: tmp_rel.to_string(),
                staging: staging.to_string(),
                live: true,
                staged_file,
            })
        }
    }

    /// Acquire one no-follow staging directory for a group of publications.
    /// Each file gets its own exclusive name in the same held directory.
    #[cfg(target_os = "linux")]
    pub fn open_publication_staging(
        &self,
        tmp_rel: &str,
    ) -> Result<PublicationStaging<'_, D>, CheckpointError> {
        self.open_publication_staging_inner(tmp_rel, &validate_rel_path(tmp_rel)?)
    }

    #[cfg(target_os = "linux")]
    fn open_publication_staging_inner(
        &self,
        tmp_rel: &str,
        components: &[String],
    ) -> Result<PublicationStaging<'_, D>, CheckpointError> {
        self.revalidate_binding()?;
        let dir = match self.walk(components, tmp_rel)? {
            Some(dir) => dir,
            None => {
                self.ensure_dir_all(tmp_rel)?;
                self.walk(components, tmp_rel)?
                    .ok_or_else(|| staging_parent_absent(tmp_rel))?
            }
        };
        let identity = dir
            .identity()
            .map_err(|e| io_err(e, "witness staging directory", tmp_rel))?;
        Ok(PublicationStaging {
            root: self,
            parent: std::sync::Arc::new(StagingParent {
                dir,
                identity,
                rel: tmp_rel.to_string(),
            }),
        })
    }
}

#[cfg(target_os = "linux")]
impl<'r, D: DirHandle> PublicationStaging<'r, D> {
    /// Retain this directory for the batch barrier after staging completes.
    pub fn hold_parent(&self) -> Result<RootedDir<D>, CheckpointError> {
        self.parent.hold(self.root)
    }

    /// Stage through the shared handle after revalidating the store root.
    pub fn stage_named(
        &self,
        staging: &str,
        bytes: &[u8],
        options: PublishOptions,
    ) -> Result<StagedPublication<'r, D>, CheckpointError> {
        validate_staging_name(staging)?;
        self.root.revalidate_binding()?;
        self.stage_validated(staging, bytes, options)
    }

    fn stage_validated(
        &self,
        staging: &str,
        bytes: &[u8],
        options: PublishOptions,
    ) -> Result<StagedPublication<'r, D>, CheckpointError> {
        let staged_file = stage_file(&self.parent.dir, &self.parent.rel, staging, bytes, options)?;
        Ok(StagedPublication {
            root: self.root,
            tmp_parent: std::sync::Arc::clone(&self.parent),
            staging: staging.to_string(),
            live: true,
            staged_file,
        })
    }
}

#[cfg(target_os = "linux")]
impl<D: DirHandle> StagingParent<D> {
    pub(super) fn hold(&self, root: &RootedDir<D>) -> Result<RootedDir<D>, CheckpointError> {
        Ok(RootedDir {
            root: self
                .dir
                .try_clone()
                .map_err(|e| io_err(e, "retain staging directory", &self.rel))?,
            identity: self.identity,
            forbidden: root.forbidden.clone(),
            no_cross_mounts: root.no_cross_mounts,
            acquired_from: None,
        })
    }
}

fn validate_staging_name(staging: &str) -> Result<(), CheckpointError> {
    if validate_rel_path(staging)?.len() != 1 {
        return Err(checkpoint_format::error::refusal(
            "fs/path-invalid",
            format!("staging name {staging:?} must be a single component"),
            JsonObject::from([("path", JsonValue::from(staging))]),
        ));
    }
    Ok(())
}

fn staging_parent_absent(tmp_rel: &str) -> CheckpointError {
    io_err(
        io::Error::from(io::ErrorKind::NotFound),
        "open staging directory",
        tmp_rel,
    )
}

fn stage_file(
    tmp_dir: &impl DirHandle,
    tmp_rel: &str,
    staging: &str,
    bytes: &[u8],
    options: PublishOptions,
) -> Result<std::fs::File, CheckpointError> {
    let mut staged = tmp_dir
        .create_staging(OsStr::new(staging))
        .map_err(|e| io_err(e, "stage", tmp_rel))?;
    options.announce("save:staging-created");
    let outcome = (|| -> Result<(), CheckpointError> {
        staged
            .write_all(bytes)
            .map_err(|e| io_err(e, "write staging", tmp_rel))?;
        if options.fsync {
            staged
                .sync_all()
                .map_err(|e| io_err(e, "fsync file", tmp_rel))?;
        }
        crate::backend::publication_identity(&staged)
            .map_err(|e| io_err(e, "witness staged identity", tmp_rel))?;
        Ok(())
    })();
    if let Err(error) = outcome {
        drop(staged);
        let _ = tmp_dir.remove_file(OsStr::new(staging));
        return Err(error);
    }
    options.announce("save:staged-synced");
    Ok(staged)
}

/// Unlink `(dir, name)` ONLY after confirming no-follow that it still denotes
/// `owned`'s exact regular-file inode. Never unlinks a foreign or displaced file.
pub(super) fn remove_if_owned<D: DirHandle>(dir: &D, name: &OsStr, owned: &std::fs::File) {
    let Ok(expected) = crate::backend::file_id(owned) else {
        return;
    };
    let Ok(current) = dir.open_file(name) else {
        return;
    };
    let same = current.metadata().is_ok_and(|m| m.is_file())
        && crate::backend::file_id(&current).ok() == Some(expected);
    drop(current);
    if same {
        let _ = dir.remove_file(name);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn non_sweepable_swap_name() -> Result<String, CheckpointError> {
    let raw = staging_name("s")?;
    // `raw` is `s-<pid hex>-<16 hex>.tmp`; use `.keep` with a dotted label so
    // `gc/tmp_sweep::is_engine_staging_name` never deletes a foreign file S
    // stranded here by a crash between the two exchanges.
    let core = raw
        .strip_prefix("s-")
        .and_then(|s| s.strip_suffix(".tmp"))
        .unwrap_or(&raw);
    Ok(format!("swap.{core}.keep"))
}

#[derive(Clone, Copy)]
pub(super) enum PromoteMode {
    Replace,
    NoReplace,
    ReplaceVerified(crate::backend::FileId),
}

pub(super) fn execute_promote_rename<D: DirHandle>(
    tmp_dir: &D,
    staging: &OsStr,
    staged_file: &std::fs::File,
    dest_dir: &D,
    dest_parent_rel: &str,
    final_name: &str,
    mode: PromoteMode,
) -> Result<(), CheckpointError> {
    let dest_name = OsStr::new(final_name);
    match mode {
        PromoteMode::Replace => tmp_dir
            .rename(staging, dest_dir, dest_name)
            .map_err(|e| io_err(e, "promote", dest_parent_rel)),
        PromoteMode::NoReplace => tmp_dir
            .rename_noreplace(staging, dest_dir, dest_name)
            .map_err(|e| io_err(e, "promote", dest_parent_rel)),
        PromoteMode::ReplaceVerified(expected_id) => {
            let source_id = crate::backend::file_id(staged_file)
                .map_err(|e| io_err(e, "witness staged source identity", dest_parent_rel))?;
            match tmp_dir.replace_verified(staging, dest_dir, dest_name, expected_id, source_id) {
                Ok(crate::backend::ReplaceVerified::Replaced) => Ok(()),
                Ok(
                    crate::backend::ReplaceVerified::IdentityChanged
                    | crate::backend::ReplaceVerified::IdentityChangedSourceUncertain,
                ) => Err(checkpoint_format::error::refusal(
                    "fs/file-identity-changed",
                    format!(
                        "destination {final_name:?} in {dest_parent_rel:?} changed identity \
                         before verified replacement"
                    ),
                    JsonObject::from([
                        ("path", JsonValue::from(dest_parent_rel)),
                        ("name", JsonValue::from(final_name)),
                    ]),
                )),
                Ok(crate::backend::ReplaceVerified::TargetAbsent) => Err(io_err(
                    io::Error::from(io::ErrorKind::NotFound),
                    "promote-replace-verified",
                    dest_parent_rel,
                )),
                Err(e) => Err(io_err(e, "promote-replace-verified", dest_parent_rel)),
            }
        }
    }
}

impl<'a, D: DirHandle> StagedPublication<'a, D> {
    /// Like [`Self::promote_noreplace`], but keeps `self` alive on error so a
    /// caller that meets a rename collision can still promote it (for example
    /// if the existing occupant cannot be flushed durably) or discard it.
    // The error hands the staged file back on a cold path; boxing it would
    // only complicate every caller.
    #[allow(clippy::result_large_err)]
    pub fn promote_noreplace_or_keep(
        mut self,
        dest_parent_rel: &str,
        final_name: &str,
        options: PublishOptions,
    ) -> Result<super::PublishOutcome, (CheckpointError, Self)> {
        match self.promote_inner(
            dest_parent_rel,
            final_name,
            options,
            PromoteMode::NoReplace,
            false,
        ) {
            Ok(outcome) => {
                self.live = false;
                Ok(outcome)
            }
            Err(error) => Err((error, self)),
        }
    }

    /// Atomically replace `(dest_parent_rel, final_name)` with this staged
    /// file ONLY while that destination still holds `expected_id`.
    ///
    /// Keeps `self` alive on error (such as `fs/file-identity-changed` or
    /// `NotFound` when the verified target vanished) so the caller can decide
    /// whether to refuse or fall back to [`Self::promote_noreplace`].
    ///
    /// On Linux/macOS, moves the staged file inside `tmp/` to a non-sweepable
    /// `swap.<pid>-<hex>.keep` name before exchanging so a crash between
    /// exchanges cannot leave a displaced foreign file under a name `tmp_sweep`
    /// would later delete. `Drop` / `discard` only ever unlink `self.staging`
    /// after verifying it still holds `self.staged_file`'s inode.
    // The error hands the staged file back on a cold path; boxing it would
    // only complicate every caller.
    #[allow(clippy::result_large_err)]
    pub fn promote_replace_verified(
        mut self,
        dest_parent_rel: &str,
        final_name: &str,
        expected_id: crate::backend::FileId,
        options: PublishOptions,
    ) -> Result<super::PublishOutcome, (CheckpointError, Self)> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut moved = None;
            for _ in 0..16 {
                let candidate = match non_sweepable_swap_name() {
                    Ok(name) => name,
                    Err(err) => return Err((err, self)),
                };
                match self.tmp_dir().rename_noreplace(
                    OsStr::new(&self.staging),
                    self.tmp_dir(),
                    OsStr::new(&candidate),
                ) {
                    Ok(()) => {
                        moved = Some(candidate);
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err((
                            io_err(e, "prepare verified replacement", dest_parent_rel),
                            self,
                        ));
                    }
                }
            }
            let Some(swap_name) = moved else {
                return Err((
                    io_err(
                        io::Error::from(io::ErrorKind::AlreadyExists),
                        "prepare verified replacement",
                        dest_parent_rel,
                    ),
                    self,
                ));
            };
            self.staging = swap_name;
        }
        match self.promote_inner(
            dest_parent_rel,
            final_name,
            options,
            PromoteMode::ReplaceVerified(expected_id),
            false,
        ) {
            Ok(outcome) => {
                self.live = false;
                Ok(outcome)
            }
            Err(error) => {
                // If `self.staging` no longer holds `self.staged_file` (e.g.
                // rollback failed or another file S2 landed there), disarm
                // `live` so neither `Drop` nor `discard` touches it.
                let still_ours = crate::backend::file_id(&self.staged_file)
                    .ok()
                    .and_then(|mine| {
                        self.tmp_dir()
                            .open_file(OsStr::new(&self.staging))
                            .ok()
                            .map(|cur| {
                                cur.metadata().is_ok_and(|m| m.is_file())
                                    && crate::backend::file_id(&cur).ok() == Some(mine)
                            })
                    })
                    .unwrap_or(false);
                if !still_ours {
                    self.live = false;
                }
                Err((error, self))
            }
        }
    }
}
