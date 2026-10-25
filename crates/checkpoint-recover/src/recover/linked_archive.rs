//! Independent decoding of the opt-in directory extension; no engine imports.
use crate::RecoverError;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::{validate_rel_path, PlatformRootedDir};
use std::collections::BTreeMap;

pub(super) struct Archive {
    root_mode: u32,
    directories: BTreeMap<String, u32>,
}

fn invalid() -> RecoverError {
    RecoverError::new("recover/linked-archive-invalid: incomplete directory archive")
}
fn mode(value: Option<&JsonValue>) -> Result<u32, RecoverError> {
    value
        .and_then(JsonValue::as_int)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n <= 0o7777)
        .ok_or_else(invalid)
}
fn path(value: Option<&JsonValue>) -> Result<String, RecoverError> {
    let path = value.and_then(JsonValue::as_str).ok_or_else(invalid)?;
    let parts = validate_rel_path(path).map_err(|_| invalid())?;
    if path.len() > 4096 || parts.len() > 32 || parts.join("/") != path {
        return Err(invalid());
    }
    Ok(path.to_string())
}
impl Archive {
    pub(super) fn parse(payload: &JsonObject) -> Result<Self, RecoverError> {
        let object = payload
            .get("linked_archive")
            .and_then(JsonValue::as_object)
            .ok_or_else(invalid)?;
        if object.get("version").and_then(JsonValue::as_int) != Some(1) {
            return Err(invalid());
        }
        let root_mode = mode(object.get("root_mode"))?;
        let rows = object
            .get("directories")
            .and_then(JsonValue::as_array)
            .ok_or_else(invalid)?;
        if rows.len() > 2048 {
            return Err(invalid());
        }
        let mut directories = BTreeMap::new();
        for row in rows {
            let row = row.as_object().ok_or_else(invalid)?;
            if directories
                .insert(path(row.get("path"))?, mode(row.get("mode"))?)
                .is_some()
            {
                return Err(invalid());
            }
        }
        let entries = payload
            .get("entries")
            .and_then(JsonValue::as_array)
            .ok_or_else(invalid)?;
        if entries.len() + rows.len() > 2048
            || !payload
                .get("skipped")
                .and_then(JsonValue::as_array)
                .is_some_and(|s| s.is_empty())
        {
            return Err(invalid());
        }
        let mut files = std::collections::BTreeSet::new();
        let mut total_bytes = 0u64;
        for entry in entries {
            let entry = entry.as_object().ok_or_else(invalid)?;
            if entry.get("kind").and_then(JsonValue::as_str) != Some("file") {
                return Err(invalid());
            }
            let size = entry
                .get("size")
                .and_then(JsonValue::as_int)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or_else(invalid)?;
            if size > 16 * 1024 * 1024 {
                return Err(invalid());
            }
            total_bytes = total_bytes.checked_add(size).ok_or_else(invalid)?;
            if total_bytes > 128 * 1024 * 1024 {
                return Err(invalid());
            }
            let hash = entry
                .get("hash")
                .and_then(JsonValue::as_str)
                .ok_or_else(invalid)?;
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(invalid());
            }
            let path = path(entry.get("path"))?;
            mode(entry.get("mode"))?;
            if directories.contains_key(&path) || !files.insert(path) {
                return Err(invalid());
            }
        }
        for name in directories.keys().chain(files.iter()) {
            if let Some((parent, _)) = name.rsplit_once('/') {
                if !directories.contains_key(parent) {
                    return Err(invalid());
                }
            }
        }
        Ok(Self {
            root_mode,
            directories,
        })
    }
    pub(super) fn directory_count(&self) -> usize {
        self.directories.len() + 1
    }
    pub(super) fn create_directories(&self, root: &PlatformRootedDir) -> Result<(), RecoverError> {
        for path in self.directories.keys() {
            root.ensure_dir_all(path)
                .map_err(|e| RecoverError::new(e.to_string()))?;
        }
        Ok(())
    }
    pub(super) fn apply_modes(&self, root: &PlatformRootedDir) -> Result<u64, RecoverError> {
        let mut stripped = u64::from(self.root_mode & 0o6000 != 0);
        // Descendants before parents, so a read-only recovered parent cannot
        // prevent applying the modes of its children.
        for (path, mode) in self.directories.iter().rev() {
            if root
                .chmod_dir(path, mode & !0o6000)
                .map_err(|e| RecoverError::new(e.to_string()))?
                .is_none()
            {
                return Err(invalid());
            }
            stripped += u64::from(mode & 0o6000 != 0);
        }
        checkpoint_fs::broker::set_linked_archive_root_mode(root, self.root_mode & !0o6000)
            .map_err(|e| RecoverError::new(e.to_string()))?;
        Ok(stripped)
    }
}

/// Existing parents are bound component-by-component, no-follow, and no
/// component may be the source store. The final output must be new under
/// a private broker-owned parent; it cannot contain unrelated existing data.
pub(super) fn acquire_output(
    out: &std::path::Path,
    store: &PlatformRootedDir,
) -> Result<PlatformRootedDir, RecoverError> {
    use std::path::{Component, Path};
    if !out.is_absolute() {
        return Err(invalid());
    }
    let name = out
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(invalid)?;
    let parent = out.parent().ok_or_else(invalid)?;
    let mut held =
        PlatformRootedDir::open(Path::new("/")).map_err(|e| RecoverError::new(e.to_string()))?;
    for component in parent.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => {
                if held.identity() == store.identity() {
                    return Err(invalid());
                }
                held = held
                    .open_child_root(part.to_str().ok_or_else(invalid)?)
                    .map_err(|e| RecoverError::new(e.to_string()))?;
            }
            _ => return Err(invalid()),
        }
    }
    if held.identity() == store.identity() {
        return Err(invalid());
    }
    let mut output = checkpoint_fs::broker::create_linked_archive_output(&held, parent, name)
        .map_err(|e| RecoverError::new(e.to_string()))?;
    output.forbid_identity(store.identity());
    Ok(output)
}
