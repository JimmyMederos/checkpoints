//! Engine-independent recovery plus relocation of a fresh linked workspace.
//! Original pointer/configuration bytes remain in the private output bundle.
use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};

use super::{linked_archive, recover_linked_archive, BudgetPolicy, RecoverError};

fn error(message: impl std::fmt::Display) -> RecoverError {
    RecoverError::new(format!("recover/linked-bundle: {message}"))
}

/// Recover both complete archives into a fresh private bundle and relocate
/// only those recovered copies. No engine API or Git executable is used.
/// Failed partial bundles remain; retry requires a different destination.
/// This is atomic publication, not a power-loss durable replacement for pins.
pub fn recover_linked_bundle(
    store: &Path,
    worktree_checkpoint: &str,
    common_checkpoint: &str,
    worktree_id: &str,
    out: &Path,
    policy: &BudgetPolicy,
) -> Result<JsonObject, RecoverError> {
    if worktree_id.is_empty()
        || worktree_id.len() > 128
        || !worktree_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
    {
        return Err(error("invalid worktree ID"));
    }
    for id in [worktree_checkpoint, common_checkpoint] {
        if id.len() != 64
            || !id
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err(error("use exact immutable checkpoint IDs"));
        }
    }
    let source = PlatformRootedDir::open(store).map_err(error)?;
    let bundle = linked_archive::acquire_output(out, &source)?;
    for (id, name) in [
        (worktree_checkpoint, "workspace"),
        (common_checkpoint, "git-common"),
    ] {
        bundle.revalidate_binding().map_err(error)?;
        let result = recover_linked_archive(store, id, &out.join(name), policy)?;
        if result.exit_code != 0 {
            return Err(error(format!(
                "{name} recovery incomplete; retained partial bundle: {}",
                result.receipt_json
            )));
        }
    }
    bundle.revalidate_binding().map_err(error)?;
    // These inputs are outside managed capture admission, but the independent
    // recovery entry point must refuse them too: a usable copy may not depend
    // on objects still held by an original repository or a remote promisor.
    for path in [
        "git-common/objects/info/alternates",
        "git-common/objects/info/http-alternates",
        "git-common/shallow",
    ] {
        if bundle.metadata(path).map_err(error)?.is_some() {
            return Err(error("external or incomplete object database is unsupported; raw recovered files retained"));
        }
    }
    for entry in bundle
        .read_dir_bounded(
            "git-common/objects/pack",
            ByteBudget::custom("linked-pack-entries", 2048),
        )
        .map_err(error)?
        .unwrap_or_default()
    {
        if entry
            .name
            .to_str()
            .is_none_or(|name| name.ends_with(".promisor"))
        {
            return Err(error(
                "promisor or unsupported pack metadata; raw recovered files retained",
            ));
        }
    }
    bundle
        .ensure_dir_all("original-metadata/other-worktrees")
        .map_err(error)?;
    bundle.ensure_dir_all("disabled-hooks").map_err(error)?;
    let admin = format!("git-common/worktrees/{worktree_id}");
    // Require the selected pointers before changing any recovered metadata.
    for path in [
        "workspace/.git".to_string(),
        format!("{admin}/gitdir"),
        format!("{admin}/commondir"),
    ] {
        let bytes = bundle
            .read_file_bounded(&path, ByteBudget::custom("linked-pointer", 4096))
            .map_err(error)?
            .ok_or_else(|| error("selected worktree metadata absent"))?;
        if path.ends_with("/commondir") && bytes != b"../..\n" && bytes != b"../.." {
            return Err(error("unsupported archived common-directory pointer"));
        }
    }
    for (from, to) in [
        (
            "workspace/.git".to_string(),
            "original-metadata/worktree.git",
        ),
        (format!("{admin}/gitdir"), "original-metadata/admin.gitdir"),
        (
            "git-common/config".to_string(),
            "original-metadata/common.config",
        ),
    ] {
        bundle.rename_noreplace(&from, to).map_err(error)?;
    }
    for (from, to) in [
        (
            "workspace/.checkpoint-workspace".to_string(),
            "original-metadata/workspace-marker",
        ),
        (
            format!("{admin}/config.worktree"),
            "original-metadata/worktree.config",
        ),
        (
            "git-common/config.worktree".to_string(),
            "original-metadata/main-worktree.config",
        ),
    ] {
        if bundle.metadata(&from).map_err(error)?.is_some() {
            bundle.rename_noreplace(&from, to).map_err(error)?;
        }
    }
    // Archived sibling registrations must not point Git back at live original
    // workspaces. Keep their exact bytes outside the active registration tree.
    for entry in bundle
        .read_dir_bounded(
            "git-common/worktrees",
            ByteBudget::custom("linked-worktrees", 2048),
        )
        .map_err(error)?
        .unwrap_or_default()
    {
        let name = entry
            .name
            .to_str()
            .ok_or_else(|| error("non-UTF8 worktree registration"))?;
        if name != worktree_id {
            checkpoint_fs::validate_rel_path(name).map_err(error)?;
            bundle
                .rename_noreplace(
                    &format!("git-common/worktrees/{}", name),
                    &format!("original-metadata/other-worktrees/{}", name),
                )
                .map_err(error)?;
        }
    }
    let text = |path: &Path| -> Result<String, RecoverError> {
        let value = path
            .to_str()
            .ok_or_else(|| error("output path is not UTF-8"))?;
        if value.contains(['\n', '\r', '\0']) {
            return Err(error("output path contains a control character"));
        }
        Ok(value.to_string())
    };
    let workspace = text(&out.join("workspace"))?;
    let gitdir = text(&out.join(&admin))?;
    for (path, bytes) in [
        ("workspace/.git".to_string(), format!("gitdir: {gitdir}\n").into_bytes()),
        (format!("{admin}/gitdir"), format!("{workspace}/.git\n").into_bytes()),
        // Original configuration may name hooks, filters, includes or paths
        // outside the bundle. Preserve it above, and publish an inert config.
        ("git-common/config".to_string(), b"[core]\nrepositoryformatversion = 0\nbare = false\nfilemode = true\nlogallrefupdates = true\nfsmonitor = false\nhooksPath = /dev/null\n".to_vec()),
    ] {
        bundle.durable_write_noreplace(&path, &bytes, Some(0o600), PublishOptions::ATOMIC_ONLY).map_err(error)?;
    }
    let receipt = JsonObject::from([
        ("version", JsonValue::Int(1)),
        ("workspace", JsonValue::from(workspace)),
        ("worktree_checkpoint", JsonValue::from(worktree_checkpoint)),
        ("common_checkpoint", JsonValue::from(common_checkpoint)),
        ("worktree_id", JsonValue::from(worktree_id)),
        ("original_metadata", JsonValue::from("original-metadata")),
        (
            "configuration",
            JsonValue::from("inert; original config retained for selective review"),
        ),
        ("archive_pins_released", JsonValue::Bool(false)),
        ("git_object_graph_verified", JsonValue::Bool(false)),
        ("power_loss_durable", JsonValue::Bool(false)),
    ]);
    let bytes =
        checkpoint_format::canonical_bytes(&JsonValue::Object(receipt.clone())).map_err(error)?;
    bundle
        .durable_write_noreplace(
            "RECOVERY.json",
            &bytes,
            Some(0o600),
            PublishOptions::ATOMIC_ONLY,
        )
        .map_err(error)?;
    Ok(receipt)
}
