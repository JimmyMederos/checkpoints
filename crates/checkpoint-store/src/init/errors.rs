use std::path::Path;

use checkpoint_format::config::STORE_FILE;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

/// The store root's final path component is a symlink (dangling or not):
/// refused, never followed — an attacker controlling the parent directory
/// must not be able to redirect the store onto a directory of their
/// choosing. ADDITIVE Rust-only code (wave-1 hardening; the JS engine never
/// defended its own bootstrap).
pub(super) fn store_root_symlink(root: &Path) -> CheckpointError {
    checkpoint_format::error::refusal(
        "store/root-symlink",
        format!(
            "refusing to open store root {}: the final path component is a symlink and the \
             parent directory is not trusted to resolve it",
            root.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root.display().to_string())),
            (
                "recover",
                JsonValue::from(
                    "create the store at a real directory path; remove the symlink at the \
                     store-root name",
                ),
            ),
        ]),
    )
}

/// The parent directory's NAME stopped resolving to the identity pinned at
/// authority acquisition (renamed/replaced in the check-to-use window).
/// Refused before ANY effect, so nothing is ever written through the
/// redirected path. ADDITIVE Rust-only code (wave-1 hardening). Unix-only
/// by construction: the dev/ino re-witness it answers is acquired in the
/// `cfg(unix)` arm of `acquire_store_root`; other platforms have no pinned
/// identity to compare against yet.
#[cfg(unix)]
pub(super) fn parent_swapped(root: &Path, parent: &Path) -> CheckpointError {
    checkpoint_format::error::refusal(
        "store/parent-swapped",
        format!(
            "the parent {} of store root {} was replaced after its authority was pinned; \
             refusing to create or open the store through a redirected path",
            parent.display(),
            root.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root.display().to_string())),
            ("parent", JsonValue::from(parent.display().to_string())),
            (
                "recover",
                JsonValue::from("retry the init on a stable parent directory"),
            ),
        ]),
    )
}

/// The publisher's root open witnessed a different identity than the
/// child-root authority acquired through the pinned parent: the store-root
/// name was swapped in between. Reuses the fs vocabulary of `RootedDir`'s
/// revalidation arm.
pub(super) fn root_identity_changed(root: &Path) -> CheckpointError {
    checkpoint_format::error::refusal(
        "fs/root-identity-changed",
        format!(
            "store root {} changed identity between authority acquisition and publisher open",
            root.display()
        ),
        JsonObject::from([("root", JsonValue::from(root.display().to_string()))]),
    )
}

/// A component ON THE PARENT PATH (not the store-root name itself) is a
/// symlink — dangling or not: refused, never followed. An attacker able to
/// plant a link anywhere above the store root must not be able to redirect
/// where the store (or its freshly created ancestors) come to life.
/// ADDITIVE Rust-only code (wave-1 hardening, second adversarial round).
pub(super) fn store_parent_symlink(root: &Path) -> CheckpointError {
    checkpoint_format::error::refusal(
        "store/parent-symlink",
        format!(
            "refusing to open store root {}: a component on the parent path is a symlink and \
             the path above the store root is not trusted to resolve it",
            root.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root.display().to_string())),
            (
                "recover",
                JsonValue::from(
                    "create the store under real directories; remove the symlink on the \
                     parent path",
                ),
            ),
        ]),
    )
}

/// The path cannot yield a store-root component at all (`/`, `.`, `..`,
/// non-UTF-8 tails): there is nothing to pin a name onto.
pub(super) fn path_invalid_root(root: &Path) -> CheckpointError {
    checkpoint_fs::error::path_invalid(
        &root.display().to_string(),
        "the store root needs a final path component that names the store directory",
    )
}

/// An ANCESTOR component of the store path is not usable as a directory
/// name at all (non-UTF-8): there is nothing to pin or create through.
pub(super) fn path_invalid_component(path: &Path) -> CheckpointError {
    checkpoint_fs::error::path_invalid(
        &path.display().to_string(),
        "the store path contains a component that is not valid UTF-8",
    )
}

pub(super) fn kdf_salt_missing(root: &str) -> CheckpointError {
    let store_file = Path::new(root).join(STORE_FILE);
    checkpoint_format::error::refusal(
        "store/kdf-salt-missing",
        format!(
            "store config at {} has lost settings.env_key_kdf; minting a new salt would make \
             every passphrase-sealed value permanently unopenable",
            store_file.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root)),
            (
                "recover",
                JsonValue::from(
                    "restore the original store.json (the salt is not secret, but it is not regenerable)",
                ),
            ),
        ]),
    )
}

pub(super) fn config_unstamped(root: &str) -> CheckpointError {
    let store_file = Path::new(root).join(STORE_FILE);
    checkpoint_format::error::refusal(
        "store/config-unstamped",
        format!(
            "store config at {} carries no integrity hash but the store has history; refusing \
             rather than stamping whatever it now says",
            store_file.display()
        ),
        JsonObject::from([
            ("root", JsonValue::from(root)),
            (
                "recover",
                JsonValue::from(
                    "restore the original store.json, or stamp it deliberately with a tool that knows what it is vouching for",
                ),
            ),
        ]),
    )
}

pub(super) fn json_invalid_utf8() -> CheckpointError {
    checkpoint_format::error::refusal(
        "json/invalid-utf8",
        "input is not valid UTF-8",
        JsonObject::new(),
    )
}
