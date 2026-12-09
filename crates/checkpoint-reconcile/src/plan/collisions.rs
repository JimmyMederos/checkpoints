//! Case-folding manifest collision detection for a whole-volume
//! case-insensitive destination.

use checkpoint_format::{JsonObject, JsonValue};

/// One way two manifest paths cannot both exist on a case-insensitive
/// destination, or cannot come back from it as they went in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Collision {
    kind: CollisionKind,
    /// The folded name the two share.
    folded: String,
    /// Two manifest paths that show it, in a fixed order.
    pub(super) paths: [String; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollisionKind {
    /// Two entries with one folded path.
    FileFile,
    /// An entry whose folded path is a folded ANCESTOR directory of another.
    FileDirectory,
    /// One directory spelled two ways: NTFS merges them, so the restored
    /// paths differ from the checkpoint's.
    DirectoryDirectory,
}

impl Collision {
    pub(super) fn why(&self) -> &'static str {
        match self.kind {
            CollisionKind::FileFile => "the same name on this filesystem",
            CollisionKind::FileDirectory => "one name used as both a file and a directory",
            CollisionKind::DirectoryDirectory => {
                "the same directory spelled two ways, which this filesystem merges"
            }
        }
    }

    pub(super) fn to_json(&self) -> JsonValue {
        let kind = match self.kind {
            CollisionKind::FileFile => "file-file",
            CollisionKind::FileDirectory => "file-directory",
            CollisionKind::DirectoryDirectory => "directory-directory",
        };
        JsonValue::Object(JsonObject::from([
            ("folded", JsonValue::Str(self.folded.clone())),
            ("kind", JsonValue::Str(kind.to_string())),
            (
                "paths",
                JsonValue::Array(self.paths.iter().cloned().map(JsonValue::Str).collect()),
            ),
        ]))
    }
}

/// Every collision among `paths` once the destination folds case the way NTFS
/// does (`checkpoint_fs::ntfs::fold_for_ntfs`, per code point, so the fold of
/// a path is the fold of its components joined). Pure and independent of the
/// order of `paths`: ties break on the spelling, and a directory is shown by
/// the least entry path below it.
///
/// Three kinds (docs/HAZARDS.md W8): two entries with one folded path; an
/// entry whose folded path is the folded ancestor directory of another entry
/// (`Foo` and `foo/bar`: one name as both a file and a directory); and one
/// directory spelled two ways (`Dir/x` and `dir/y`: NTFS merges the two, so
/// `dir/y` would come back as `Dir/y` and the tree would not round-trip).
/// Directories are implicit in a manifest, so they are read off the entry
/// paths.
pub(super) fn case_collisions(paths: &[&str]) -> Vec<Collision> {
    use std::collections::BTreeMap;
    let mut out: Vec<Collision> = Vec::new();

    // File and file: the same folded whole path. One row per ADJACENT equal
    // pair in (folded, spelling) order.
    let mut folded: Vec<(String, &str)> = paths
        .iter()
        .map(|p| (checkpoint_fs::ntfs::fold_for_ntfs(p), *p))
        .collect();
    folded.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    for pair in folded.windows(2) {
        if pair[0].0 == pair[1].0 {
            out.push(Collision {
                kind: CollisionKind::FileFile,
                folded: pair[0].0.clone(),
                paths: [pair[0].1.to_string(), pair[1].1.to_string()],
            });
        }
    }

    // Every directory the entries imply: folded -> spelling -> least entry
    // path below it.
    let mut dirs: BTreeMap<String, BTreeMap<&str, &str>> = BTreeMap::new();
    for path in paths {
        let mut end = 0;
        while let Some(at) = path[end..].find('/') {
            end += at;
            let spelling = &path[..end];
            let below = dirs
                .entry(checkpoint_fs::ntfs::fold_for_ntfs(spelling))
                .or_default()
                .entry(spelling)
                .or_insert(path);
            if *path < *below {
                *below = path;
            }
            end += 1;
        }
    }
    // Directory and directory: one folded directory, several spellings.
    for (fold, spellings) in &dirs {
        let shown: Vec<&&str> = spellings.values().collect();
        for pair in shown.windows(2) {
            out.push(Collision {
                kind: CollisionKind::DirectoryDirectory,
                folded: fold.clone(),
                paths: [pair[0].to_string(), pair[1].to_string()],
            });
        }
    }
    // File and directory: an entry named like a directory some entry sits in.
    for (fold, path) in &folded {
        if let Some(spellings) = dirs.get(fold) {
            // The least spelling's least entry stands for the directory.
            if let Some(below) = spellings.values().next() {
                out.push(Collision {
                    kind: CollisionKind::FileDirectory,
                    folded: fold.clone(),
                    paths: [path.to_string(), below.to_string()],
                });
            }
        }
    }
    // Each phase above emits in folded order and the phases run in a fixed
    // order, so the rows are already in one order whatever the input order.
    out
}
