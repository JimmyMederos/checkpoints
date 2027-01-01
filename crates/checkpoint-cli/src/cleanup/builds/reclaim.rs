//! An external build claim authorizes inspection, never recursive removal.
//! Only a fresh, separately confirmed list of verified executables can move.
use super::*;
use checkpoint_format::{canonical_bytes, sha256_hex};
use checkpoint_workspace::inventory::archive::Binary;
use std::os::unix::fs::MetadataExt;

mod cargo;

struct Selection {
    id: String,
    project: Project,
    held: PlatformRootedDir,
    files: Vec<Binary>,
    allocated: u64,
    doc: JsonObject,
}

fn changed() -> CliError {
    error(
        "builds/changed",
        "external build changed. Run ckpt builds plan again",
    )
}

fn select(
    account: &PlatformRootedDir,
    path: &str,
    idle: Duration,
    sudo: bool,
) -> Result<Selection, CliError> {
    account.assert_path_binding(&projects::state_dir().ok_or_else(changed)?)?;
    let state = Catalog::load(account)?;
    let target = Path::new(path);
    let root = state
        .parent(path)
        .ok_or_else(|| error("builds/unregistered", "unknown build parent"))?;
    let claim = state
        .claims
        .iter()
        .find(|c| same_path(Path::new(&c.path), target))
        .ok_or_else(|| error("builds/unclaimed", "this target has no recorded owner"))?;
    let released = claim
        .released
        .ok_or_else(|| error("builds/claimed", "the build claim is still active"))?;
    if claim.review_only {
        return Err(error(
            "builds/needs-owner",
            "this automatic reservation covered pre-existing output without a recorded handoff",
        ));
    }
    let (_, ownership) = state.ownership()?;
    if state.active_for(claim) {
        return Err(error(
            "builds/in-use",
            "an agent is still using this build or checkout",
        ));
    }
    if !SystemTime::now()
        .duration_since(UNIX_EPOCH + Duration::from_nanos(released))
        .is_ok_and(|age| age >= idle)
    {
        return Err(error(
            "builds/recent",
            "release is too recent or in the future",
        ));
    }
    let parent = root.open()?;
    let project = projects::registered_project(Path::new(&root.project))?;
    let checkout_id = identity(&claim.checkout)?;
    if real(&claim.checkout)? != claim.checkout
        || claim.checkout_id.as_deref() != Some(&checkout_id)
    {
        return Err(error(
            "builds/checkout",
            "claiming checkout is missing, replaced, or has no saved identity",
        ));
    }
    validate_checkout(root, &claim.checkout)?;
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(changed)?;
    let mut held = parent.open_child_root_no_xdev(name)?;
    held.refuse_mount_crossing();
    if real(path)? != path
        || identity(path)? != claim.identity
        || protect::repository(target)?.is_some()
        || projects::state_dir().is_some_and(|p| path_within(&p, target))
    {
        return Err(changed());
    }
    let files = cargo::inspect(target, &held, released)?;
    let mut rows = Vec::new();
    let mut allocated = 0;
    for file in &files {
        let meta = fs::symlink_metadata(target.join(file.source()))?;
        rows.push(
            JsonObject::from([
                ("source", file.source().into()),
                ("recovery_path", file.path.as_str().into()),
                ("sha256", file.planned_hash().ok_or_else(changed)?.into()),
                ("mode", format!("{:04o}", file.mode).into()),
                (
                    "identity",
                    format!(
                        "{}:{}:{}:{}",
                        meta.dev(),
                        meta.ino(),
                        meta.ctime(),
                        meta.ctime_nsec()
                    )
                    .into(),
                ),
                ("allocated_bytes", view::number(file.allocated)),
                ("original_bytes", view::number(file.size)),
            ])
            .into(),
        );
        allocated += file.allocated;
    }
    held.assert_path_binding(target)?;
    let doc = JsonObject::from([
        ("schema", 1.into()),
        ("target", path.into()),
        ("project", root.project.as_str().into()),
        ("project_id", root.project_id.as_str().into()),
        ("parent_id", root.identity.as_str().into()),
        ("claim", claim.value()),
        ("ownership", ownership.into()),
        ("idle_seconds", view::number(idle.as_secs())),
        ("sudo_scan", sudo.into()),
        ("files", Value::Array(rows)),
        ("allocated_bytes", view::number(allocated)),
    ]);
    let digest = sha256_hex(&canonical_bytes(&doc.clone().into())?);
    Ok(Selection {
        id: format!("artifact-{}", &digest[..24]),
        project,
        held,
        files,
        allocated,
        doc,
    })
}

pub(super) fn run(
    parsed: &ParsedArgs,
    out: &mut impl Write,
    command: &str,
    args: &[String],
) -> Result<i32, CliError> {
    let (path, requested) = match (command, args) {
        ("plan", [path]) => (real(path)?, None),
        ("apply", [path, id]) if parsed.flag_bool("yes") => (real(path)?, Some(id)),
        _ => return Err(usage()),
    };
    let age = parsed.flag("idle").unwrap_or("24h");
    let idle = stale::parse_age(age).ok_or_else(usage)?;
    let sudo = crate::ws_sudo_scan::sudo_scan_requested(parsed.flag_bool("sudo-scan"))?;
    let target = Path::new(&path);
    let (account, guard) = lock_account()?;
    let refresh = || select(&account, &path, idle, sudo);
    let Selection {
        id,
        project,
        held,
        files,
        allocated,
        mut doc,
    } = refresh()?;
    if requested.is_some_and(|r| *r != id) {
        return Err(changed());
    }
    let locks = cargo::lock_profiles(&held, &files)?;
    let (seen, asked) = checkpoint_workspace::activity::holders(target, sudo);
    if !seen.holders.is_empty() {
        return Err(error("builds/in-use", "a process still holds this target"));
    }
    if asked.is_err() || !seen.process_scan || !seen.unreadable_processes.is_empty() {
        return Err(error(
            "builds/incomplete",
            "could not inspect all processes. See ckpt builds --help",
        ));
    }
    doc.set("action", command.into());
    doc.set("selection", id.as_str().into());
    let mut lines = vec![format!("External Cargo output  ·  {target:?}")];
    for file in &files {
        lines.push(format!(
            "  {}  {:?}",
            crate::emit::bytes(file.allocated as f64),
            file.source()
        ));
    }
    if requested.is_some() {
        let mut volumes = space::Volumes::default();
        volumes.observe(target);
        volumes.observe(&projects::state_dir().ok_or_else(changed)?);
        let receipt = archive::save(&project, target, &held, &id, &files, sudo, || {
            if refresh()?.id != id {
                return Err(changed());
            }
            Ok(())
        })
        .map_err(|e| {
            let why = e
                .checkpoint()
                .map(|c| c.message.clone())
                .unwrap_or_else(|| format!("{e:?}"));
            error(
                "builds/archive",
                format!(
                    "{why}. Check the original paths. Published archives appear in ckpt cleanup history"
                ),
            )
        })?;
        let saved = allocated - receipt.archive_allocated_bytes;
        lines.push(format!(
            "Archived {} files in {:?}. Gzip copies use {} less than the originals.",
            receipt.files,
            receipt.path,
            crate::emit::bytes(saved as f64)
        ));
        recover::recovery_command(&mut doc, &mut lines, &receipt.path);
        doc.set("archive", receipt.doc);
        doc.set("allocation_reduction_bytes", view::number(saved));
        doc.set(
            "archive_allocated_bytes",
            view::number(receipt.archive_allocated_bytes),
        );
        doc.set("volumes", volumes.finish(&mut lines));
    } else {
        lines.push(format!(
            "Would archive {} files and remove only the verified originals. No files changed.",
            files.len()
        ));
        let mut argv = vec![
            "ckpt", "builds", "apply", &path, &id, "--yes", "--idle", age,
        ];
        if sudo {
            argv.push("--sudo-scan");
        }
        view::command(&mut doc, &mut lines, "apply_argv", &argv);
    }
    drop(locks);
    drop(guard);
    emit(parsed, &doc.into(), &lines, out)?;
    Ok(0)
}
