//! Price regular file contents in the proposed batch. Git identities and
//! cached observations never establish which bytes are present.
use super::*;
use checkpoint_capture::{
    stable_read::read_buffered, walk_tree_strict, Boundary, IgnoreSet, StatStamp, WalkBudgets,
    WalkEntryKind,
};
use checkpoint_format::ContentHash;
use checkpoint_history::StoreReader;

const MAX_FILES: u64 = 250_000;
const MAX_BYTES: u64 = 2 << 30;
const MAX_FILE: u64 = 64 << 20;

#[derive(Default)]
pub(in crate::cleanup) struct Payload {
    pub distinct: u64,
    pub existing: u64,
}

type Objects = BTreeMap<ContentHash, u64>;

// A batch row has no exclusions. Rewalk under a held root and check the
// inventory before opening any files. A link contributes no blob payload.
fn collect(row: &Row, objects: &mut Objects) -> Result<(), CliError> {
    let f = row.facts.as_ref().ok_or_else(changed)?;
    let path = Path::new(&row.path);
    let mut root = PlatformRootedDir::open(path)?;
    root.refuse_mount_crossing();
    let id = root.identity();
    if id.device != f.device || id.inode != u128::from(f.inode) || !f.excluded.is_empty() {
        return Err(changed());
    }
    let walk = walk_tree_strict(
        &root,
        &Boundary::new(path),
        &IgnoreSet::none(),
        WalkBudgets {
            max_depth: 128,
            max_entries: MAX_FILES,
        },
    )?;
    if !walk.skipped.is_empty()
        || !walk.mounts.is_empty()
        || !walk.nested_worktrees.is_empty()
        || !walk.unclear_worktrees.is_empty()
        || walk.entries.len() as u64 != f.rescue_files
    {
        return Err(changed());
    }
    let mut remaining = f.rescue_bytes;
    for item in walk.entries {
        let WalkEntryKind::File { size, .. } = item.kind else {
            continue;
        };
        remaining = remaining.checked_sub(size).ok_or_else(changed)?;
        let read = read_buffered(&root, &item.path, size.min(MAX_FILE), &())?;
        let meta = root.metadata(&item.path)?.ok_or_else(changed)?;
        let stamp = meta
            .facts
            .as_ref()
            .and_then(|m| StatStamp::from_facts(meta.len, m));
        if read.bytes.len() as u64 != size || stamp.is_none() || stamp != item.stamp {
            return Err(changed());
        }
        objects.insert(ContentHash::new(read.hash)?, size);
    }
    if remaining != 0 {
        return Err(changed());
    }
    root.assert_path_binding(path)?;
    Ok(())
}

// Keep a single set of digests per project, even on a shared device.
// Charge a missing object once and only credit verified existing bytes.
fn existing(store: &StoreReader, hash: &ContentHash, size: u64) -> Result<bool, CliError> {
    match store.blobs.size(hash) {
        Err(e) if e.code == "cas/missing-object" => Ok(false),
        Err(e) => Err(e.into()),
        Ok(n) if n == size && store.blobs.read_bytes_bounded(hash, size)?.len() as u64 == size => {
            Ok(true)
        }
        _ => Err(changed()),
    }
}

pub(in crate::cleanup) fn measure(
    plan: &Plan,
    batch: &BTreeSet<usize>,
    stores: &[Option<(HandleIdentity, bool)>],
) -> Result<BTreeMap<u64, Payload>, CliError> {
    let mut groups = BTreeMap::<usize, Vec<&Row>>::new();
    let (mut files, mut bytes) = (MAX_FILES, MAX_BYTES);
    for &i in batch {
        let row = &plan.rows[i];
        let f = row.facts.as_ref().ok_or_else(changed)?;
        files = files.checked_sub(f.rescue_files).ok_or_else(changed)?;
        bytes = bytes.checked_sub(f.rescue_bytes).ok_or_else(changed)?;
        groups.entry(row.project).or_default().push(row);
    }

    let mut totals = BTreeMap::<u64, Payload>::new();
    for (project, rows) in groups {
        let (id, _) = stores[project].ok_or_else(changed)?;
        let repo = &plan.projects[project];
        let mut objects = Objects::new();
        for row in rows {
            collect(row, &mut objects)?;
        }
        let path = &repo.project.dir;
        let main = PlatformRootedDir::open(path)?;
        let store_path = path.join(DEFAULT_STORE_DIR);
        let held = if repo.store_exists {
            main.open_child_root(DEFAULT_STORE_DIR)?
        } else {
            if main.metadata(DEFAULT_STORE_DIR)?.is_some() {
                return Err(changed());
            }
            main
        };
        if held.identity() != id {
            return Err(changed());
        }
        let reader = repo
            .store_exists
            .then(|| StoreReader::from_authority(&store_path, &held))
            .transpose()?;
        let total = totals.entry(id.device).or_default();
        for (hash, size) in objects {
            total.distinct += size;
            if let Some(reader) = &reader {
                if existing(reader, &hash, size)? {
                    total.existing += size;
                }
            }
        }
        held.assert_path_binding(if repo.store_exists { &store_path } else { path })?;
    }
    Ok(totals)
}
