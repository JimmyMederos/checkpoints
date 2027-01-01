//! The backup belongs to the user, outside the worktree and its Git
//! administration. No checkpoint store, garbage collector or timer owns it.
use super::*;
use checkpoint_format::{canonical_bytes, sha256_hex};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

pub(super) struct Receipt {
    pub path: PathBuf,
    pub files: usize,
    pub archive_allocated_bytes: u64,
    pub doc: Value,
}

pub(super) fn directory(project: &Project) -> Option<PathBuf> {
    let key = sha256_hex(project.common.as_os_str().as_encoded_bytes());
    Some(crate::projects::state_dir()?.join(format!("output-{}", &key[..24])))
}

/// Reclaim judges the entire worktree. Only verified, individually listed
/// artifacts can be archived while the branch has local commits.
pub(super) fn keeps_commits(opts: Options, facts: &inventory::Facts) -> bool {
    (opts.archive_output || opts.recommend)
        && facts.unpushed.is_some()
        && !facts.binaries.is_empty()
        && facts.binaries.iter().all(|b| b.detected())
}

pub(super) fn check_reclaim(judged: &mut stale::Judged, opts: Options, facts: &inventory::Facts) {
    if keeps_commits(opts, facts) {
        judged
            .reasons
            .retain(|r| r.cannot_tell || r.code != "ws/unpushed-commits");
    }
}

fn stop(msg: &str) -> CliError {
    error("cleanup/archive", msg)
}

fn create(path: &Path, tree: &Path, project: &Project) -> Result<PlatformRootedDir, CliError> {
    let state = path.parent().ok_or_else(|| stop("no state directory"))?;
    let base = state.parent().ok_or_else(|| stop("no state base"))?;
    let ancestor = base
        .ancestors()
        .find(|p| p.is_dir())
        .ok_or_else(|| stop("no state base"))?;
    use checkpoint_fs::ntfs::{path_within, real_path};
    let resolved = real_path(ancestor)?;
    if path_within(&resolved, &real_path(tree)?)
        || path_within(&resolved, &real_path(&project.dir)?)
        || protect::worktrees(project)?
            .iter()
            .filter_map(|r| r.path.as_deref())
            .any(|p| path_within(&resolved, p))
        || base
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(stop(
            "choose an XDG_STATE_HOME outside the project and worktree",
        ));
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state)?;
    let root = crate::projects::open(state)?;
    root.assert_path_binding(state)?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| stop("invalid archive path"))?;
    let folder = if root.metadata(name)?.is_none() {
        root.create_private_child_root(name)?
    } else {
        root.open_private_child_root_no_xdev(name)?
    };
    // Sync the parent entries too, including a first-use XDG state base.
    for dir in state.ancestors() {
        if !PlatformRootedDir::open(dir)?.sync_held_directory()? {
            return Err(stop("could not sync the archive path"));
        }
        if checkpoint_fs::ntfs::same_path(dir, ancestor) {
            break;
        }
    }
    folder.assert_path_binding(path)?;
    Ok(folder)
}

pub(super) fn run(
    project: &Project,
    tree: &Path,
    held: &PlatformRootedDir,
    id: &str,
    before: &inventory::Facts,
    opts: Options,
    plan: &Plan,
) -> Result<Receipt, CliError> {
    let recheck = || {
        held.assert_path_binding(tree)?;
        plan.recheck_ownership(tree)?;
        if let Some(context) = &plan.context {
            context.unchanged()?;
        }
        let fresh = if opts.recommend {
            inventory::inspect_recommended(project, tree)
        } else {
            inventory::inspect_archives(project, tree)
        }
        .map_err(|e| error("cleanup/changed", e))?;
        if fresh.fingerprint != before.fingerprint
            || fresh.binaries.is_empty()
            || !fresh.unknown.is_empty()
            || (opts.recommend && (fresh.changes.partial || !fresh.changes.paths.is_empty()))
            || fresh.staged
            || fresh.in_progress.is_some()
            || fresh.nested
            || fresh.unpushed.is_none()
            || (fresh.unpushed != Some(0) && !keeps_commits(opts, &fresh))
            || fresh.untracked_excluded != 0
        {
            return Err(error(
                "cleanup/changed",
                "archive selection changed. Preview again",
            ));
        }
        Ok(fresh)
    };
    let facts = recheck()?;
    save(
        project,
        tree,
        held,
        id,
        &facts.binaries,
        opts.sudo_scan,
        || recheck().map(drop),
    )
}

/// Share durability, verification, and guarded removal across both kinds
/// of output. The caller must refresh its own authority after compression.
pub(super) fn save(
    project: &Project,
    tree: &Path,
    held: &PlatformRootedDir,
    id: &str,
    binaries: &[inventory::archive::Binary],
    sudo_scan: bool,
    recheck: impl FnOnce() -> Result<(), CliError>,
) -> Result<Receipt, CliError> {
    if !(1..=32).contains(&binaries.len()) {
        return Err(stop("an output archive must contain 1 to 32 files"));
    }
    let detected = binaries[0].detected();
    if binaries.iter().any(|file| file.detected() != detected) {
        return Err(stop("inconsistent archive selection"));
    }
    let base = directory(project).ok_or_else(|| stop("no archive directory"))?;
    let folder = create(&base, tree, project)?;
    // Never overwrite or reuse an interrupted attempt.
    let (name, dest) = folder.create_private_dir(id)?;
    let path = base.join(&name);
    let mut pending = inventory::archive::Pending::new(&folder, &name, &dest);
    let staged = (|| -> Result<_, CliError> {
        if !folder.sync_held_directory()? {
            return Err(stop("could not sync the new archive directory"));
        }
        let mut copies = Vec::new();
        let mut files = Vec::new();
        for binary in binaries {
            let copy = binary.copy(held, &mut pending)?;
            let mut file = JsonObject::from([
                ("source", binary.path.as_str().into()),
                ("gzip", copy.name.as_str().into()),
                (
                    "unpack_argv",
                    Value::Array(vec![
                        "gzip".into(),
                        "-dk".into(),
                        "--".into(),
                        path.join(&copy.name).to_string_lossy().as_ref().into(),
                    ]),
                ),
                ("sha256", copy.hash.as_str().into()),
                ("mode", format!("{:04o}", binary.mode).into()),
                ("original_bytes", view::number(binary.size)),
                ("allocated_bytes", view::number(binary.allocated)),
                ("archive_allocated_bytes", view::number(copy.allocated)),
            ]);
            if detected {
                file.remove("unpack_argv");
            } else if binary.planned_hash().is_some() {
                file.set("external_source", binary.source().into());
            }
            files.push(Value::Object(file));
            copies.push(copy);
        }
        let doc = Value::Object(JsonObject::from([
            ("schema", Value::Int(if detected { 2 } else { 1 })),
            ("worktree", tree.to_string_lossy().as_ref().into()),
            ("directory", path.to_string_lossy().as_ref().into()),
            ("files", Value::Array(files)),
        ]));
        let manifest = canonical_bytes(&doc).map_err(|_| stop("cannot encode archive manifest"))?;
        if manifest.len() as u64 > ByteBudget::STORE_CONFIG.bytes
            || ![tree, &path]
                .iter()
                .all(|p| p.is_absolute() && p.to_str().is_some_and(|s| s.len() <= 4096))
        {
            return Err(stop("archive receipt exceeds recovery limits"));
        }
        if !dest
            .durable_write_noreplace(
                "manifest.json",
                &manifest,
                Some(0o600),
                PublishOptions::DURABLE,
            )?
            .dir_synced
        {
            return Err(stop("could not sync the archive receipt"));
        }
        Ok((doc, manifest, copies))
    })();
    let (doc, manifest, copies) = match staged {
        Ok(done) => done,
        Err(failure) => {
            if let Err(why) = pending.discard(&path) {
                let allocated = accounting::walk(&dest, &path, &mut 1024, 0)
                    .map(|n| format!("{n} allocated bytes"))
                    .unwrap_or_else(|_| "allocation unknown".to_owned());
                let message = failure
                    .checkpoint()
                    .map(|e| e.message.as_str())
                    .unwrap_or("archive write failed");
                return Err(stop(&format!(
                    "{message}. Rollback stopped at {path:?} ({allocated}). {}",
                    why.message
                )));
            }
            return Err(failure);
        }
    };
    drop(pending);
    // No original moves until ALL copies and their manifest are durable.
    // Compression can take time. Repeat the worktree and process checks.
    recheck()?;
    let (seen, asked) = checkpoint_workspace::activity::holders(tree, sudo_scan);
    if asked.is_err()
        || !seen.process_scan
        || !seen.unreadable_processes.is_empty()
        || !seen.holders.is_empty()
    {
        return Err(stop(
            "output directory is in use or the process check is incomplete",
        ));
    }
    for (binary, copy) in binaries.iter().zip(&copies) {
        held.assert_path_binding(tree)?;
        dest.assert_path_binding(&path)?;
        if dest
            .read_file_bounded("manifest.json", ByteBudget::STORE_CONFIG)?
            .as_deref()
            != Some(&manifest)
        {
            return Err(stop("archive receipt changed"));
        }
        binary.remove_verified(held, &dest, copy)?;
    }
    Ok(Receipt {
        path,
        files: copies.len(),
        archive_allocated_bytes: copies.iter().map(|c| c.allocated).sum(),
        doc,
    })
}
