//! `ckpt materialize <ref> <new-dir>`: write a checkpoint out as a NEW
//! directory.
//!
//! ```text
//! ckpt materialize <ref> <new-dir> [--no-sync] [--threads <n>] [--store <dir>] [--json]
//! ```
//!
//! The target must not exist and its parent must. Nothing existing is ever
//! written, replaced or deleted: the tree is built in a private staging
//! directory beside the target and placed with one no-replace rename
//! (`checkpoint_reconcile::fresh`). The store is only read (no lock, no
//! head moves). Exit 0 placed, 1 a refusal (the target exists, a damaged
//! object, ...), 2 usage.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue, RecordId};
use checkpoint_fs::{lexical_resolve, PlatformRootedDir};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_reconcile::{
    stage_new_tree, Boundary, Durability, FreshOptions, FreshReport, TreeManifest,
};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};

/// Document schema of the `--json` report.
pub const MATERIALIZE_SCHEMA: i64 = 1;

fn usage(message: impl Into<String>, got: &str) -> CliError {
    refusal(
        "cli/usage",
        message.into(),
        JsonObject::from([("got", JsonValue::from(got))]),
    )
    .into()
}

pub(crate) fn cmd_materialize(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let (reference, raw_target) = match parsed.positional.as_slice() {
        [reference, target] => (reference.as_str(), target.as_str()),
        [] | [_] => {
            return Err(usage(
                "materialize takes a checkpoint and a new directory: \
                 `ckpt materialize <ref> <new-dir>`",
                &parsed.positional.join(" "),
            ))
        }
        more => {
            return Err(usage(
                "materialize takes exactly one checkpoint and one new directory",
                &more[2..].join(" "),
            ))
        }
    };
    let threads = match parsed.flag("threads") {
        None => checkpoint_reconcile::default_write_threads(),
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=64).contains(&n) => n,
            _ => {
                return Err(usage(
                    format!("--threads takes a whole number from 1 to 64; got {raw:?}"),
                    raw,
                ))
            }
        },
    };
    let durability = if parsed.flag_bool("no-sync") {
        Durability::Recreatable
    } else {
        Durability::Durable
    };
    let started = Instant::now();
    let opened = resolve_store(parsed)?;
    let store = &opened.store;

    // The checkpoint and its files manifest, read (and hashed) first: a
    // reference that does not resolve writes nothing.
    let resolved = store.resolve(Some(reference))?;
    if parsed.flag_bool("exact-id") && resolved.id != *reference {
        return Err(refusal("materialize/ambiguous","The reference no longer resolves to the requested full checkpoint ID. No files were written.", JsonObject::new()).into());
    }
    let record = store.records.read(&RecordId::new(resolved.id.as_str())?)?;
    let payload = read_manifest(&store.blobs, &store.registry, &record, FILES_LANE)?;
    let manifest = TreeManifest::from_payload(&payload)?;

    let target = resolve_target(raw_target)?;
    let (parent_path, name) = split_target(&target, raw_target)?;
    refuse_unsafe_parent(&parent_path)?;
    let store_root = checkpoint_fs::ntfs::real_path(&store.paths.root)
        .unwrap_or_else(|_| lexical_resolve(&store.paths.root));
    if checkpoint_fs::ntfs::path_within(&target, &store_root) {
        return Err(refusal(
            "materialize/target-in-store",
            format!(
                "{} is inside the store {}; a tree is never written into the store",
                target.display(),
                store_root.display()
            ),
            JsonObject::from([("target", JsonValue::from(target.display().to_string()))]),
        )
        .into());
    }
    let parent = PlatformRootedDir::open(&parent_path)?;

    let options = FreshOptions {
        durability,
        threads,
        ..FreshOptions::default()
    };
    let target_detail = |mut err: checkpoint_format::CheckpointError| {
        err.detail
            .set("target", JsonValue::from(target.display().to_string()));
        err
    };
    let staged =
        stage_new_tree(&parent, &name, &manifest, &store.blobs, &options).map_err(target_detail)?;
    // The parent path still leads to the directory held since the start,
    // with no link on the way: otherwise the tree would be placed somewhere
    // the path no longer names. Checked last, just before the rename.
    checkpoint_format::seam::pause_point("fresh-tree:staged-before-place");
    let still = checkpoint_fs::ntfs::real_path(&parent_path)
        .is_ok_and(|real| checkpoint_fs::ntfs::same_path(&real, &parent_path))
        && PlatformRootedDir::open(&parent_path)
            .map(|p| p.identity() == parent.identity())
            .unwrap_or(false);
    if !still {
        let left = staged.staging_name().to_string();
        let cleaned = staged.discard();
        let mut message = format!(
            "{} was moved or replaced while the tree was being written; nothing was placed",
            parent_path.display()
        );
        if cleaned.is_err() {
            message.push_str(&format!(
                ". The staging directory {left} in the directory that was there could not be \
                 removed; nothing reads it"
            ));
        }
        return Err(refusal(
            "materialize/parent-moved",
            message,
            JsonObject::from([("target", JsonValue::from(target.display().to_string()))]),
        )
        .into());
    }
    let placed = staged.place().map_err(target_detail)?;
    let elapsed = started.elapsed();
    let document = report_json(&resolved.id, &target, durability, &placed, elapsed);
    let lines = report_lines(&resolved.id, &target, durability, &placed, elapsed);
    emit(parsed, &document, &lines, stdout)?;
    Ok(0)
}

/// `<new-dir>` made absolute against the working directory, its parent
/// resolved (symlinks too, as any path the person typed) and its own name
/// kept as typed.
fn resolve_target(raw: &str) -> Result<PathBuf, CliError> {
    let path = Path::new(raw);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let lexical = lexical_resolve(&absolute);
    match (lexical.parent(), lexical.file_name()) {
        // real-path: raw on purpose. The target is printed as resolved here
        // (verbatim on Windows); every comparison with it goes through
        // `checkpoint_fs::ntfs::{same_path, path_within}`.
        (Some(parent), Some(name)) => match std::fs::canonicalize(parent) {
            Ok(real) => Ok(real.join(name)),
            Err(err) => Err(refusal(
                "materialize/no-parent",
                format!(
                    "{} does not exist or cannot be read ({err}); materialize creates only \
                     the new directory itself, not its parents",
                    parent.display()
                ),
                JsonObject::from([("target", JsonValue::from(raw))]),
            )
            .into()),
        },
        _ => Err(refusal(
            "materialize/target-invalid",
            format!("{raw} names no new directory"),
            JsonObject::from([("target", JsonValue::from(raw))]),
        )
        .into()),
    }
}

fn split_target(target: &Path, raw: &str) -> Result<(PathBuf, String), CliError> {
    let parent = target.parent().map(Path::to_path_buf);
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string);
    match (parent, name) {
        (Some(parent), Some(name)) => Ok((parent, name)),
        _ => Err(refusal(
            "materialize/target-invalid",
            format!("{raw} is not a name ckpt can create (it must be valid UTF-8)"),
            JsonObject::from([("target", JsonValue::from(raw))]),
        )
        .into()),
    }
}

/// The parent must be a directory other users cannot rename entries in (the
/// staging directory and the placed tree live there): owned by this user or
/// root, and not writable by everyone unless sticky (the `ws restore` rule).
fn refuse_unsafe_parent(parent: &Path) -> Result<(), CliError> {
    let meta = std::fs::metadata(parent)?;
    if !meta.is_dir() {
        return Err(refusal(
            "materialize/no-parent",
            format!("{} is not a directory", parent.display()),
            JsonObject::new(),
        )
        .into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode();
        let me = checkpoint_fs::account::effective_uid();
        let foreign_owner = me.is_some_and(|me| meta.uid() != me && meta.uid() != 0);
        let world_renames = mode & 0o002 != 0 && mode & 0o1000 == 0;
        if foreign_owner || world_renames {
            return Err(refusal(
                "materialize/parent-unsafe",
                format!(
                    "{} is {}, so another user could rename the new tree or its staging \
                     directory while it is written; choose a directory only you control",
                    parent.display(),
                    if foreign_owner {
                        "owned by another user"
                    } else {
                        "writable by everyone without the sticky bit"
                    }
                ),
                JsonObject::new(),
            )
            .into());
        }
    }
    Ok(())
}

fn boundary_word(boundary: &Boundary) -> String {
    match boundary {
        Boundary::ProtectedName(name) => format!("protected name {name}"),
        Boundary::CheckpointStore => "the checkpoint store".to_string(),
        Boundary::StateFloor => "a state floor".to_string(),
        Boundary::NestedWorktree(dir) => format!("the Git worktree {dir}"),
    }
}

fn report_json(
    id: &str,
    target: &Path,
    durability: Durability,
    report: &FreshReport,
    elapsed: std::time::Duration,
) -> JsonValue {
    let inert: Vec<JsonValue> = report
        .inert
        .iter()
        .map(|(path, boundary)| {
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(path.as_str())),
                ("boundary", JsonValue::from(boundary_word(boundary))),
            ]))
        })
        .collect();
    JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(MATERIALIZE_SCHEMA)),
        ("checkpoint", JsonValue::from(id)),
        ("target", JsonValue::from(target.display().to_string())),
        ("files", JsonValue::Int(report.files as i64)),
        ("links", JsonValue::Int(report.links as i64)),
        ("directories", JsonValue::Int(report.directories as i64)),
        ("bytes", JsonValue::Int(report.bytes as i64)),
        (
            "durable",
            JsonValue::Bool(durability == Durability::Durable),
        ),
        ("synced", JsonValue::Bool(report.synced)),
        ("not_written", JsonValue::Array(inert)),
        (
            "staging_left",
            report
                .staging_left
                .as_ref()
                .map(|name| {
                    JsonValue::from(
                        target
                            .parent()
                            .unwrap_or(target)
                            .join(name)
                            .display()
                            .to_string(),
                    )
                })
                .unwrap_or(JsonValue::Null),
        ),
        ("elapsed_ms", JsonValue::Int(elapsed.as_millis() as i64)),
    ]))
}

fn report_lines(
    id: &str,
    target: &Path,
    durability: Durability,
    report: &FreshReport,
    elapsed: std::time::Duration,
) -> Vec<String> {
    let mut lines = vec![format!(
        "materialized {} into {}: {} file(s), {} link(s), {} director{}, {} in {:.2} s",
        &id[..id.len().min(8)],
        target.display(),
        report.files,
        report.links,
        report.directories,
        if report.directories == 1 { "y" } else { "ies" },
        bytes(report.bytes as f64),
        elapsed.as_secs_f64()
    )];
    lines.push(match durability {
        Durability::Durable => "on disk (synced before it was placed)".to_string(),
        Durability::Recreatable => {
            "--no-sync: not synced, so a power loss in the next seconds can lose or tear files \
             in it; make it again from the store if the machine went down"
                .to_string()
        }
    });
    if !report.inert.is_empty() {
        lines.push(format!(
            "{} path(s) of the checkpoint were not written because they are inside a \
             protected boundary, first {} ({})",
            report.inert.len(),
            report.inert[0].0,
            boundary_word(&report.inert[0].1)
        ));
    }
    if let Some(left) = &report.staging_left {
        lines.push(format!(
            "the empty staging directory {} could not be removed; remove it",
            target.parent().unwrap_or(target).join(left).display()
        ));
    }
    lines
}
