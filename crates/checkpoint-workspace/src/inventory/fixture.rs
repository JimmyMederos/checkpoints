//! A directory shaped like a store can be plain versioned project data.
//! Never infer that from its name or from a clean Git status. Account for
//! every directory and raw blob against the commit seen in this scan.
use super::{evidence, Metadata, MetadataExt, Path, PlatformRootedDir};
use checkpoint_fs::ByteBudget;
use std::collections::BTreeMap;

type Entries = BTreeMap<String, String>;

pub(super) struct Fixtures<'a> {
    tree: &'a Path,
    entries: std::cell::OnceCell<Option<Entries>>,
    remaining: u64,
}

impl<'a> Fixtures<'a> {
    pub fn new(tree: &'a Path) -> Self {
        Self {
            tree,
            entries: Default::default(),
            // Shared across all matches. Beyond this, keep the nested-store refusal.
            remaining: 8 * 1024 * 1024,
        }
    }

    /// The original walk counts all children, including subdirectories.
    /// Matching each one plus this count catches missing paths too.
    pub fn count(&self, head: &str, prefix: &str) -> Option<u64> {
        let entries = self
            .entries
            .get_or_init(|| committed(self.tree, head))
            .as_ref()?;
        let n = entries
            .range(prefix.to_owned()..)
            .take_while(|(path, _)| path.starts_with(prefix))
            .count();
        (n > 0).then_some(n as u64)
    }

    pub fn matches(
        &mut self,
        dir: &PlatformRootedDir,
        name: &str,
        rel: &str,
        meta: &Metadata,
    ) -> bool {
        let Some(expected) = self
            .entries
            .get()
            .and_then(Option::as_ref)
            .and_then(|map| map.get(rel))
        else {
            return false;
        };
        if meta.is_dir() {
            return expected.starts_with("040000 tree ");
        }
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > self.remaining {
            return false;
        }
        let mode = if meta.mode() & 0o100 == 0 {
            "100644 blob "
        } else {
            "100755 blob "
        };
        let Some(oid) = expected.strip_prefix(mode) else {
            return false;
        };
        let Ok(Some(bytes)) =
            dir.read_file_bounded(name, ByteBudget::custom("tracked store file", meta.len()))
        else {
            return false;
        };
        self.remaining -= meta.len();
        if bytes.len() as u64 != meta.len() {
            return false;
        }
        match oid.len() {
            40 => {
                checkpoint_gitread::hash_object("blob", &bytes).is_ok_and(|id| id.to_hex() == oid)
            }
            64 => {
                let mut raw = format!("blob {}\0", bytes.len()).into_bytes();
                raw.extend_from_slice(&bytes);
                checkpoint_format::sha256_hex(&raw) == oid
            }
            _ => false,
        }
    }
}

fn committed(tree: &Path, head: &str) -> Option<Entries> {
    let bytes = evidence::run(tree, &["ls-tree", "-rtz", "--full-tree", head]).ok()?;
    let mut entries = Entries::new();
    for row in std::str::from_utf8(&bytes).ok()?.split_terminator('\0') {
        let (object, path) = row.split_once('\t')?;
        if entries.insert(path.to_owned(), object.to_owned()).is_some() {
            return None;
        }
    }
    Some(entries)
}
