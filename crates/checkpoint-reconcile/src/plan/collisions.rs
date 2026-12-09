//! Case-folding manifest collision detection (whole-volume and per-directory).

use std::collections::{BTreeMap, HashMap, HashSet};

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::ntfs::fold_for_ntfs;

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

/// Every collision among `paths` once the whole destination folds case the way
/// NTFS does (`checkpoint_fs::ntfs::fold_for_ntfs`, per code point).
pub(super) fn case_collisions(paths: &[&str]) -> Vec<Collision> {
    collisions_with_key(paths, fold_for_ntfs)
}

/// Collisions among `paths` when ONLY directories in `folding_dirs` (exact
/// root-relative spellings, `""` for the root) fold their immediate children.
/// Component by component: a `-F` child inside a `+F` parent does NOT inherit
/// folding.
pub(super) fn case_collisions_for_dirs(paths: &[&str], folding_dirs: &[String]) -> Vec<Collision> {
    if folding_dirs.is_empty() {
        return Vec::new();
    }
    let folding: HashSet<&str> = folding_dirs.iter().map(String::as_str).collect();
    collisions_with_key(paths, |path| key_for_folding_dirs(path, &folding))
}

fn key_for_folding_dirs(path: &str, folding: &HashSet<&str>) -> String {
    let mut key = String::with_capacity(path.len());
    let mut exact_prefix = String::new();
    for (idx, part) in path.split('/').enumerate() {
        if idx > 0 {
            key.push('/');
        }
        if folding.contains(exact_prefix.as_str()) {
            key.push_str(&fold_for_ntfs(part));
        } else {
            key.push_str(part);
        }
        if !exact_prefix.is_empty() {
            exact_prefix.push('/');
        }
        exact_prefix.push_str(part);
    }
    key
}

fn collisions_with_key(paths: &[&str], key_of: impl Fn(&str) -> String) -> Vec<Collision> {
    let mut out: Vec<Collision> = Vec::new();

    // File and file: the same key. One row per ADJACENT equal pair in
    // (key, spelling) order.
    let mut folded: Vec<(String, &str)> = paths.iter().map(|p| (key_of(p), *p)).collect();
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

    // Every directory the entries imply: key -> spelling -> least entry below it.
    let mut dirs: BTreeMap<String, BTreeMap<&str, &str>> = BTreeMap::new();
    for path in paths {
        let mut end = 0;
        while let Some(at) = path[end..].find('/') {
            end += at;
            let spelling = &path[..end];
            let below = dirs
                .entry(key_of(spelling))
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
            if let Some(below) = spellings.values().next() {
                out.push(Collision {
                    kind: CollisionKind::FileDirectory,
                    folded: fold.clone(),
                    paths: [path.to_string(), below.to_string()],
                });
            }
        }
    }
    out
}

/// Parent directories (root-relative, `""` for the root) that could affect
/// case-collision outcomes on a per-directory-casefold filesystem.
///
/// Returns an empty list whenever no two manifest paths collide even under
/// whole-volume NTFS folding, so ordinary manifests make ZERO directory probes.
pub fn candidate_collision_parents(paths: &[&str]) -> Vec<String> {
    let mut file_groups: HashMap<String, Vec<&str>> = HashMap::with_capacity(paths.len());
    let mut dir_groups: HashMap<String, HashSet<&str>> = HashMap::new();
    for &path in paths {
        file_groups
            .entry(fold_for_ntfs(path))
            .or_default()
            .push(path);
        for (at, _) in path.match_indices('/') {
            let dir = &path[..at];
            dir_groups
                .entry(fold_for_ntfs(dir))
                .or_default()
                .insert(dir);
        }
    }
    let mut parents = HashSet::new();
    let mut push_parents = |rel: &str| {
        parents.insert(String::new());
        for (at, _) in rel.match_indices('/') {
            parents.insert(rel[..at].to_string());
        }
    };
    for (fold, group) in &file_groups {
        if group.len() > 1 || dir_groups.contains_key(fold) {
            for &path in group {
                push_parents(path);
            }
        }
    }
    for (fold, spellings) in &dir_groups {
        if spellings.len() > 1 || file_groups.contains_key(fold) {
            for &dir in spellings {
                push_parents(dir);
            }
        }
    }
    let mut out: Vec<String> = parents.into_iter().collect();
    out.sort();
    out
}
