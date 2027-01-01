//! One private store per original project path. Keep the project identity
//! *inside* the receipt so a replacement folder can still find the old
//! history for recovery, but can never take its place for run or undo.
use std::cell::RefCell;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use checkpoint_format::config::{assert_store_ownership, decode_config, STORE_FILE};
use checkpoint_format::{
    canonical_bytes, parse_json_bytes, sha256_hex, stringify_json, JsonObject, JsonValue,
};
use checkpoint_fs::ntfs::{path_within, real_path, same_path};
use checkpoint_fs::{
    account::effective_uid, lexical_resolve, mounts, open_directory_nofollow, ByteBudget, Existing,
    PlatformRootedDir as Dir,
};

use super::fail;
use crate::projects;
use crate::store::{CliError, DEFAULT_STORE_DIR};

pub(crate) const FILE: &str = "actions.json";
pub(crate) const MAX: ByteBudget = ByteBudget::custom("action history", 16 << 20);
pub(crate) const HISTORIES: ByteBudget = ByteBudget::custom("action histories", 256);

// Treat the project as a lookup key only. Never visit an original checkout
// named in a receipt. Vault::open revalidates the full envelope under lock.
pub(crate) fn saved_roots() -> Result<(Vec<PathBuf>, bool), CliError> {
    let state = projects::state_dir().ok_or_else(damaged)?;
    let actions = state.join("actions");
    let folder = match directory(Path::new("/"), &state, &actions, false) {
        Err(e) if e.checkpoint().is_some_and(|e| e.code == "action/missing") => {
            return Ok((vec![], false))
        }
        other => other?.0,
    };
    let entries = folder.walk_list(&folder.walk_root()?, "", HISTORIES)?;
    let mut paths = Vec::new();
    let mut incomplete = false;
    for entry in entries {
        let key = entry.name.to_str().unwrap_or_default();
        let path = || -> Result<PathBuf, CliError> {
            let child = folder.open_private_child_root_no_xdev(key)?;
            let doc = parse_json_bytes(&receipt(&child)?).map_err(|_| damaged())?;
            let project = doc
                .as_object()
                .and_then(|o| o.get("project"))
                .and_then(JsonValue::as_str)
                .ok_or_else(damaged)?;
            if project.len() > 4096 || sha256_hex(project.as_bytes()) != key {
                return Err(damaged());
            }
            Ok(PathBuf::from(project))
        };
        match path() {
            Ok(p) => paths.push(p),
            Err(_) => incomplete = true,
        }
    }
    paths.sort();
    Ok((paths, incomplete))
}

fn damaged() -> CliError {
    fail(
        "action/damaged",
        "action history is missing, changed or damaged. The existing state was left in place",
    )
}

fn changed() -> CliError {
    fail("action/changed", "the original project directory changed. Use action history or recover to inspect the saved work")
}

fn overlap() -> CliError {
    fail(
        "action/overlap",
        "choose an XDG_STATE_HOME outside the project and any Git repository",
    )
}

fn private(dir: &Dir) -> Result<(), CliError> {
    let (uid, mode) = dir.owner_and_mode()?;
    if Some(uid) != effective_uid() || mode & 0o077 != 0 {
        return Err(fail(
            "action/not-private",
            "action state directories must be owned by you and private (mode 0700)",
        ));
    }
    Ok(())
}

fn sync(dir: &Dir) -> Result<(), CliError> {
    if !dir.sync_directory("")? {
        return Err(fail(
            "action/sync",
            "could not sync the action state directory",
        ));
    }
    Ok(())
}

fn witness(path: &Path) -> Result<String, CliError> {
    if !real_path(path).is_ok_and(|p| same_path(&p, path)) {
        return Err(changed());
    }
    projects::identity(path).map_err(|_| changed())
}

// Linux device numbers may change on remount. Require both the inode
// and the birth time to match before accepting a different device number
// in a *saved* store identity. Live witnesses always compare in full.
fn same_store(recorded: &str, current: &str) -> bool {
    if recorded == current {
        return true;
    }
    matches!((recorded.split_once(':'), current.split_once(':')),
        (Some((dev, old)), Some((_, new)))
            if dev.parse::<u64>().is_ok() && old.contains(':') && old == new)
}

// Compare the locations *inside* their filesystems too. A bind of a child
// directory onto the state path can hide the project from a walk of "..".
// Resolve the yet-to-be-created suffix through the last existing parent.
fn disjoint(root: &Path, parent: &Dir, at: &Path, state: &Path) -> Result<(), CliError> {
    let source = Dir::open(root)?;
    let table = std::fs::read("/proc/self/mountinfo")?;
    let place = |dir: &Dir, path: &Path| -> Result<_, CliError> {
        let id = dir.mount_id()?.ok_or_else(overlap)?;
        mounts::place_in(&table, id, path).ok_or_else(overlap)
    };
    let (dev, src) = place(&source, root)?;
    let (other, dst) = place(parent, at)?;
    // Both names are normalized Linux paths from this walk.
    let dst = dst.join(state.strip_prefix(at).map_err(|_| overlap())?);
    if (dev == other && (path_within(&src, &dst) || path_within(&dst, &src)))
        || source.identity() == parent.identity()
    {
        return Err(overlap());
    }
    Ok(())
}

// Open every state component through its parent before even attempting
// to create the next one. A symlink anywhere in XDG_STATE_HOME refuses.
fn directory(
    root: &Path,
    state: &Path,
    path: &Path,
    create: bool,
) -> Result<(Dir, bool), CliError> {
    let mut at = PathBuf::from("/");
    let mut dir = Dir::open(&at)?;
    let mut fresh = false;
    for component in path.iter().skip(1) {
        if dir.metadata(".git")?.is_some()
            || (dir.metadata("HEAD")?.is_some()
                && dir.metadata("objects")?.is_some()
                && dir.metadata("refs")?.is_some())
        {
            return Err(overlap());
        }
        let name = component.to_str().ok_or_else(overlap)?;
        let child = at.join(component);
        fresh = dir.metadata(name)?.is_none();
        if fresh {
            if !create {
                return Err(fail(
                    "action/missing",
                    "no action history for this project path",
                ));
            }
            if path_within(state, &at) {
                disjoint(root, &dir, &at, state)?;
            }
            let next = match dir.create_private_child_root(name) {
                Ok(next) => next,
                Err(e) if e.code == "EEXIST" => {
                    // Another creator won mkdir. Apply the same no-link
                    // and mount restrictions as for any existing child.
                    fresh = false;
                    if path_within(&child, state) {
                        dir.open_child_root_no_xdev(name)?
                    } else {
                        dir.open_child_root(name)?
                    }
                }
                Err(e) => return Err(e.into()),
            };
            sync(&dir)?;
            dir = next;
        } else if path_within(&child, state) {
            dir = dir.open_child_root_no_xdev(name)?;
        } else {
            dir = dir.open_child_root(name)?;
        }
        at = child;
        if path_within(&at, state) {
            private(&dir)?;
            if create && same_path(&at, state) {
                disjoint(root, &dir, &at, state)?;
            }
        }
    }
    dir.assert_path_binding(path)?;
    Ok((dir, fresh))
}

pub(super) struct Vault {
    pub(super) store: PathBuf,
    root: PathBuf,
    state: PathBuf,
    source_id: String,
    store_id: String,
    dir: Dir,
    lock: File,
    // The last published bytes, witnessed again before every replacement.
    digest: RefCell<String>,
}

impl Drop for Vault {
    fn drop(&mut self) {
        // An unrelated thread may be between fork and exec and briefly
        // share this open file description. Release our flock explicitly.
        let _ = self.lock.unlock();
    }
}

impl Vault {
    pub(super) fn reader(&self) -> Result<checkpoint_history::StoreReader, CliError> {
        let dir = self
            .dir
            .open_private_child_root_no_xdev(DEFAULT_STORE_DIR)?;
        Ok(checkpoint_history::StoreReader::from_authority(
            &self.store,
            &dir,
        )?)
    }

    pub(super) fn open(root: &Path, create: bool) -> Result<Self, CliError> {
        let state = projects::state_dir().ok_or_else(|| {
            fail(
                "action/no-state",
                "set an absolute XDG_STATE_HOME or HOME for action history",
            )
        })?;
        Self::open_at(root, create, &state)
    }

    fn open_at(root: &Path, create: bool, state: &Path) -> Result<Self, CliError> {
        for path in [root, state] {
            if !path.is_absolute()
                || path.to_str().is_none()
                || lexical_resolve(path).as_os_str() != path.as_os_str()
            {
                return Err(fail(
                    "action/path",
                    "use absolute, normalized UTF-8 paths for the project and state directory",
                ));
            }
        }
        if path_within(root, state) || path_within(state, root) {
            return Err(overlap());
        }
        let source = create.then(|| witness(root)).transpose()?;
        let key = sha256_hex(root.as_os_str().as_encoded_bytes());
        let path = state.join("actions").join(&key);
        let (dir, fresh) = directory(root, state, &path, create)?;
        // Only the successful mkdir may lock an uninitialized directory.
        // Otherwise a concurrent reader could take the lock first, force
        // the creator to exit busy, and strand an empty directory forever.
        // Never initialize over a lost or interrupted receipt.
        if !fresh && dir.metadata(FILE)?.is_none() {
            return Err(fail(
                "action/receipt-missing",
                format!(
                    "Missing {FILE} in {path:?}. Retry after any first setup finishes. If it is still missing, stop action writers and preserve this entire folder. \
                     If the first setup was interrupted, move the folder aside intact and retry. \
                     For existing history, restore its matching {FILE} from backup."
                ),
            ));
        }
        let lock = open_directory_nofollow(&path)?.ok_or_else(damaged)?;
        let meta = lock.metadata()?;
        if meta.dev() != dir.identity().device || u128::from(meta.ino()) != dir.identity().inode {
            return Err(damaged());
        }
        // waits: Linux only, and never wait behind a running agent command.
        lock.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => fail(
                "action/busy",
                "another action is using this project. Wait for it to finish",
            ),
            std::fs::TryLockError::Error(e) => e.into(),
        })?;
        dir.assert_path_binding(&path)?;
        let store = path.join(DEFAULT_STORE_DIR);
        let (source_id, digest) = if fresh {
            let id = source.ok_or_else(changed)?;
            let held = dir.create_private_child_root(DEFAULT_STORE_DIR)?;
            sync(&dir)?;
            held.assert_path_binding(&store)?;
            let init =
                checkpoint_store::init_store(&store, &key, &key, crate::mutations::now_epoch_ms)?;
            if !init.created {
                return Err(damaged());
            }
            held.assert_path_binding(&store)?;
            (id, String::new())
        } else {
            let bytes = receipt(&dir)?;
            let doc = parse_json_bytes(&bytes).map_err(|_| damaged())?;
            let id = doc
                .as_object()
                .and_then(|o| o.get("source_id"))
                .and_then(JsonValue::as_str)
                .ok_or_else(damaged)?;
            (id.to_owned(), sha256_hex(&bytes))
        };
        let vault = Self {
            store_id: projects::identity(&store).map_err(|_| damaged())?,
            store,
            root: root.to_path_buf(),
            state: state.to_path_buf(),
            dir,
            source_id,
            lock,
            digest: digest.into(),
        };
        if fresh {
            vault.check(root)?;
            vault.publish(JsonValue::Null)?;
        } else {
            vault.read()?;
            if create {
                vault.check(root)?;
            }
        }
        Ok(vault)
    }

    fn storage(&self) -> Result<(), CliError> {
        let path = self.store.parent().unwrap();
        let key = path.file_name().unwrap().to_str().unwrap();
        // The command may have changed state ancestors, including their
        // permissions, since the lock was taken. Re-walk without creating.
        let (now, _) = directory(&self.root, &self.state, path, false)?;
        if now.identity() != self.dir.identity() {
            return Err(damaged());
        }
        let store = self.dir.open_child_root_no_xdev(DEFAULT_STORE_DIR)?;
        private(&store)?;
        if witness(&self.store).map_err(|_| damaged())? != self.store_id {
            return Err(damaged());
        }
        let bytes = store
            .read_file_bounded(STORE_FILE, ByteBudget::STORE_CONFIG)?
            .ok_or_else(damaged)?;
        let name = self.store.to_str().unwrap();
        let config = decode_config(std::str::from_utf8(&bytes).map_err(|_| damaged())?, name)?;
        assert_store_ownership(&config, key, key, name)?;
        if config.schema_version() != Some("3.0") || config.integrity().is_none() {
            return Err(damaged());
        }
        Ok(())
    }

    pub(super) fn check(&self, root: &Path) -> Result<(), CliError> {
        if !same_path(root, &self.root) || witness(root)? != self.source_id {
            return Err(changed());
        }
        self.storage()?;
        let digest = self.digest.borrow();
        if !digest.is_empty() && *digest != sha256_hex(&receipt(&self.dir)?) {
            return Err(damaged());
        }
        Ok(())
    }

    fn encode(&self, data: JsonValue, store_id: &str) -> Result<Vec<u8>, CliError> {
        let mut doc = JsonObject::from([
            ("schema", 1.into()),
            ("project", self.root.to_str().unwrap().into()),
            ("source_id", self.source_id.as_str().into()),
            ("store_id", store_id.into()),
            ("data", data),
        ]);
        let checksum = sha256_hex(&canonical_bytes(&doc.clone().into())?);
        doc.set("checksum", checksum.into());
        let bytes = stringify_json(&doc.into())?.into_bytes();
        if bytes.len() as u64 > MAX.bytes {
            return Err(fail("action/full", "action history exceeds 16 MiB"));
        }
        Ok(bytes)
    }

    pub(super) fn read(&self) -> Result<Option<JsonObject>, CliError> {
        self.storage()?;
        let bytes = receipt(&self.dir)?;
        if *self.digest.borrow() != sha256_hex(&bytes) {
            return Err(damaged());
        }
        let mut envelope = parse_json_bytes(&bytes)
            .ok()
            .and_then(JsonValue::into_object)
            .ok_or_else(damaged)?;
        let data = envelope.remove("data").ok_or_else(damaged)?;
        let saved = envelope
            .get("store_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(damaged)?;
        // Check the full envelope, including unknown fields, the version,
        // this project path, the identity of its store, and the checksum.
        if !same_store(saved, &self.store_id) || self.encode(data.clone(), saved)? != bytes {
            return Err(damaged());
        }
        match data {
            JsonValue::Null => Ok(None),
            JsonValue::Object(object) => Ok(Some(object)),
            _ => Err(damaged()),
        }
    }

    pub(super) fn write(&self, doc: JsonObject) -> Result<(), CliError> {
        self.check(&self.root)?;
        self.publish(doc.into())
    }

    fn publish(&self, data: JsonValue) -> Result<(), CliError> {
        let bytes = self.encode(data, &self.store_id)?;
        let old = self.digest.borrow();
        let outcome = self
            .dir
            .durable_write_locked(FILE, &bytes, 0o600, &|entry| match entry {
                _ if witness(&self.root).ok().as_ref() != Some(&self.source_id)
                    || witness(&self.store).ok().as_ref() != Some(&self.store_id) =>
                {
                    Err(checkpoint_format::error::refusal(
                        "action/changed",
                        "the project or action store changed while saving",
                        JsonObject::new(),
                    ))
                }
                Existing::Absent if old.is_empty() => Ok(()),
                Existing::File(file)
                    if read_private(file).is_ok_and(|b| sha256_hex(&b) == *old) =>
                {
                    checkpoint_format::seam::crash_point("action:receipt-staged");
                    Ok(())
                }
                _ => Err(checkpoint_format::error::refusal(
                    "action/changed",
                    "action history changed during this operation",
                    JsonObject::new(),
                )),
            })?;
        drop(old);
        if !outcome.dir_synced {
            return Err(fail("action/sync", "could not sync the action history"));
        }
        self.digest.replace(sha256_hex(&bytes));
        Ok(())
    }
}

fn read_private(file: &File) -> Result<Vec<u8>, CliError> {
    read_bounded(file, MAX.bytes)
}

fn read_bounded(file: &File, limit: u64) -> Result<Vec<u8>, CliError> {
    let limit = limit.min(MAX.bytes);
    let meta = file.metadata()?;
    if Some(meta.uid()) != effective_uid()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > limit
    {
        return Err(damaged());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(damaged());
    }
    Ok(bytes)
}

// Advisory counts only. Never open a checkout or store named in a receipt.
pub(crate) fn receipt_count(dir: &Dir, key: &str, limit: u64) -> Result<u64, CliError> {
    let file = dir.open_regular_file(FILE)?.ok_or_else(damaged)?;
    let raw = read_bounded(&file, limit)?;
    let mut doc = parse_json_bytes(&raw)
        .ok()
        .and_then(JsonValue::into_object)
        .ok_or_else(damaged)?;
    let checksum = doc.remove("checksum").ok_or_else(damaged)?;
    let project = doc
        .get("project")
        .and_then(JsonValue::as_str)
        .ok_or_else(damaged)?;
    let count = match doc.get("data") {
        Some(JsonValue::Null) => 0,
        Some(JsonValue::Object(data)) => data
            .get("actions")
            .and_then(JsonValue::as_array)
            .ok_or_else(damaged)?
            .len() as u64,
        _ => return Err(damaged()),
    };
    if doc.get("schema") != Some(&1.into())
        || project.len() > 4096
        || sha256_hex(project.as_bytes()) != key
        || checksum != sha256_hex(&canonical_bytes(&doc.into())?).into()
    {
        return Err(damaged());
    }
    Ok(count)
}

fn receipt(dir: &Dir) -> Result<Vec<u8>, CliError> {
    read_private(&dir.open_regular_file(FILE)?.ok_or_else(damaged)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_testdir::TestDir;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn setup() -> (TestDir, PathBuf, PathBuf) {
        let tmp = TestDir::new("ckpt-action-vault");
        let root = tmp.join("project");
        let state = tmp.join("state/ckpt");
        fs::create_dir(&root).unwrap();
        (tmp, root, state)
    }

    fn sample() -> JsonObject {
        JsonObject::from([("message", "héllo".into()), ("count", 9.into())])
    }

    #[test]
    fn private_locked_and_outside_an_ordinary_folder() {
        let (_tmp, root, state) = setup();
        let open = |create| Vault::open_at(&root, create, &state);
        assert!(open(false).is_err());
        assert!(!state.exists());
        let v = open(true).unwrap();
        assert!(v.read().unwrap().is_none());
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(v.check(&root).is_err());
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        for path in [
            &state,
            &state.join("actions"),
            v.store.parent().unwrap(),
            &v.store,
        ] {
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o700);
        }
        let err = open(false).err().unwrap();
        assert_eq!(err.checkpoint().unwrap().code, "action/busy");
        v.write(sample()).unwrap();
        assert_eq!(
            fs::metadata(v.store.parent().unwrap().join(FILE))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
        // Model a fork that still holds a copy of the descriptor.
        let _other = v.lock.try_clone().unwrap();
        drop(v);
        assert_eq!(open(false).unwrap().read().unwrap(), Some(sample()));
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }

    #[test]
    fn loss_and_replacement_leave_only_recovery_by_original_path() {
        let (tmp, root, state) = setup();
        let open = |create| Vault::open_at(&root, create, &state);
        let v = open(true).unwrap();
        v.write(sample()).unwrap();
        let moved = tmp.join("moved");
        fs::rename(&root, &moved).unwrap();
        assert!(v.check(&root).is_err());
        assert!(v.write(JsonObject::new()).is_err());
        drop(v);
        assert_eq!(open(false).unwrap().read().unwrap(), Some(sample()));
        fs::create_dir(&root).unwrap();
        assert!(open(true).is_err());
        let v = open(false).unwrap();
        assert_eq!(v.read().unwrap(), Some(sample()));
        assert!(v.check(&root).is_err());
        assert!(v.check(&moved).is_err());
        assert!(v.write(JsonObject::new()).is_err());
        fs::remove_dir(&root).unwrap();
        symlink(&moved, &root).unwrap();
        assert!(v.check(&root).is_err());
    }

    #[test]
    fn refuses_overlap_links_and_shared_state_before_writing() {
        let (tmp, root, state) = setup();
        let open = |at: &Path| Vault::open_at(&root, true, at);
        assert!(open(&root.join("state/ckpt")).is_err());
        assert!(open(&tmp).is_err());
        symlink(&root, state.parent().unwrap()).unwrap();
        assert!(open(&state).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_file(state.parent().unwrap()).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open(&state).is_err());
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
        fs::create_dir(tmp.join(".git")).unwrap();
        assert!(open(&tmp.join("elsewhere/ckpt")).is_err());
        assert!(!tmp.join("elsewhere").exists());
    }

    #[test]
    fn an_interrupted_first_start_names_the_folder_and_preserves_it() {
        let (_tmp, root, state) = setup();
        let key = sha256_hex(root.as_os_str().as_encoded_bytes());
        let path = state.join("actions").join(key);
        let (held, _) = directory(&root, &state, &path, true).unwrap();
        let error = Vault::open_at(&root, true, &state).err().unwrap();
        let error = error.checkpoint().unwrap();
        assert_eq!(error.code, "action/receipt-missing");
        assert!(error.message.contains(path.to_str().unwrap()));
        assert!(error.message.contains("move the folder aside intact"));
        held.assert_path_binding(&path).unwrap();
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    }

    #[test]
    fn damaged_missing_or_aliased_receipt_is_never_overwritten() {
        let (tmp, root, state) = setup();
        let open = || Vault::open_at(&root, true, &state);
        let v = open().unwrap();
        v.write(sample()).unwrap();
        let file = v.store.parent().unwrap().join(FILE);
        let link = tmp.join("other");
        fs::hard_link(&file, &link).unwrap();
        assert!(v.write(JsonObject::new()).is_err());
        assert!(v.read().is_err());
        fs::remove_file(&link).unwrap();
        let damaged = fs::read_to_string(&file)
            .unwrap()
            .replace("héllo", "changed");
        fs::write(&file, &damaged).unwrap();
        assert!(v.write(JsonObject::new()).is_err());
        drop(v);
        assert_eq!(
            open().err().unwrap().checkpoint().unwrap().code,
            "action/damaged"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), damaged);
        fs::rename(&file, &link).unwrap();
        assert_eq!(
            open().err().unwrap().checkpoint().unwrap().code,
            "action/receipt-missing"
        );
        assert!(!file.exists());
        symlink(&link, &file).unwrap();
        assert!(open().is_err());
        fs::remove_file(&file).unwrap();
        fs::rename(&link, &file).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(MAX.bytes + 1)
            .unwrap();
        assert!(open().is_err());
    }

    #[test]
    fn a_changed_device_number_requires_a_matching_inode_and_birth_time() {
        assert!(same_store("1:2:3", "4:2:3"));
        for other in ["4:2", "4:5:3", "4:2:6"] {
            assert!(!same_store("1:2:3", other));
        }
        assert!(!same_store("1:2", "4:2"));
        let (_tmp, root, state) = setup();
        let v = Vault::open_at(&root, true, &state).unwrap();
        let (_, suffix) = v.store_id.split_once(':').unwrap();
        if !suffix.contains(':') {
            return;
        }
        let saved = format!("0:{suffix}");
        let bytes = v.encode(sample().into(), &saved).unwrap();
        let file = v.store.parent().unwrap().join(FILE);
        drop(v);
        fs::write(&file, &bytes).unwrap();
        let reopened = Vault::open_at(&root, false, &state).unwrap();
        assert_eq!(reopened.read().unwrap(), Some(sample()));
        assert_eq!(fs::read(file).unwrap(), bytes);
    }

    #[test]
    fn a_reader_cannot_lock_an_uninitialized_vault_ahead_of_its_creator() {
        let (_tmp, root, state) = setup();
        let key = sha256_hex(root.as_os_str().as_encoded_bytes());
        let path = state.join("actions").join(key);
        let (_dir, fresh) = directory(&root, &state, &path, true).unwrap();
        assert!(fresh);
        let lock = open_directory_nofollow(&path).unwrap().unwrap();
        lock.try_lock().unwrap();
        for create in [false, true] {
            let err = Vault::open_at(&root, create, &state).err().unwrap();
            // A contender checked for the receipt before attempting the
            // directory lock, even if the creator hadn't locked it yet.
            assert_eq!(err.checkpoint().unwrap().code, "action/receipt-missing");
        }
    }

    #[test]
    fn a_copied_config_cannot_replace_the_checkpoint_store() {
        let (tmp, root, state) = setup();
        let v = Vault::open_at(&root, true, &state).unwrap();
        let saved = tmp.join("saved");
        fs::rename(&v.store, &saved).unwrap();
        v.dir.create_private_child_root(DEFAULT_STORE_DIR).unwrap();
        fs::copy(saved.join(STORE_FILE), v.store.join(STORE_FILE)).unwrap();
        assert!(v.check(&root).is_err());
        drop(v);
        assert!(Vault::open_at(&root, true, &state).is_err());
    }
}
