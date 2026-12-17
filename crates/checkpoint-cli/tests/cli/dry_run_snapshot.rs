use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::sha256_hex;

#[derive(Debug, PartialEq, Eq)]
enum Contents {
    Directory,
    File(String),
    Link(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Entry {
    path: PathBuf,
    contents: Contents,
    mode: u32,
    modified: std::time::SystemTime,
}

/// The mode; Windows has only the read-only attribute.
fn mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::mode(meta);
    #[cfg(not(unix))]
    u32::from(meta.permissions().readonly())
}

pub(super) fn snapshot(root: &Path) -> Vec<Entry> {
    fn walk(root: &Path, path: &Path, entries: &mut Vec<Entry>) {
        let meta = fs::symlink_metadata(path).unwrap();
        let contents = if meta.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &entry.unwrap().path(), entries);
            }
            Contents::Directory
        } else if meta.is_symlink() {
            Contents::Link(fs::read_link(path).unwrap())
        } else {
            Contents::File(sha256_hex(&fs::read(path).unwrap()))
        };
        entries.push(Entry {
            path: path.strip_prefix(root).unwrap().to_owned(),
            contents,
            mode: mode(&meta),
            // Directory mtime also catches scratch entries created and removed.
            modified: meta.modified().unwrap(),
        });
    }

    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

pub(super) fn unchanged(root: &Path, before: &[Entry], args: &[&str]) {
    let after = snapshot(root);
    assert!(
        after == before,
        "{args:?} changed the tree or the store\nfirst differing entry: {:?}\nentry counts: {} before, {} after",
        before.iter().zip(&after).find(|(a, b)| a != b),
        before.len(),
        after.len(),
    );
}
