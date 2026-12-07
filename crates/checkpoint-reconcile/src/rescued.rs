//! WHAT THE RESCUE HOLDS, path by path.
//!
//! A restore may delete or replace only what its rescue holds: a file that
//! has changed since the rescue read it has bytes that exist nowhere else.
//! This is the table the executor checks against, built from the very
//! payload the rescue was recorded from (the digests the capture computed
//! from the bytes it read), so "what the rescue holds" is not a second
//! opinion about the tree, it is the rescue.
//!
//! The comparison is by CONTENT: the executor hashes the file it is about to
//! remove or replace, on the handle it removes or replaces, and compares with
//! the digest here (docs/HAZARDS.md S2-1). Times and sizes play no part,
//! because a program that writes through a memory mapping or a descriptor it
//! already holds moves neither the modification time nor the change time of
//! a page that is already dirty. Only the recorded size is used, as a quick
//! way to see a difference without reading anything.
//!
//! A path with no row is NOT in the rescue (created after it, skipped by it,
//! over its size limit, a special file): the executor refuses to touch it.

use std::path::Path;

use checkpoint_format::{CheckpointError, JsonValue};

/// What the rescue recorded for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RescuedEntry<'a> {
    /// A regular file: the SHA-256 of its bytes and their count.
    File { digest: &'a [u8; 32], size: u64 },
    /// A symbolic link, by its target.
    Link { target: &'a str },
}

/// One row of the table. Paths and link targets live in one string (`arena`)
/// so that a hundred thousand rows are two allocations, not three hundred
/// thousand small ones that would pin the memory of the payload they were
/// read from (measured: 50 MB of peak working set at 100k files).
#[derive(Debug, Clone)]
struct Row {
    path_at: u32,
    path_len: u32,
    /// `u32::MAX` marks a file; otherwise the link target's length.
    target_len: u32,
    target_at: u32,
    digest: [u8; 32],
    size: u64,
}

/// The rescue's table, sorted by path for lookup.
#[derive(Debug, Clone, Default)]
pub struct RescueDigests {
    arena: String,
    rows: Vec<Row>,
    ignore: Option<checkpoint_capture::IgnoreSet>,
}

/// Windows compares names without regard to case; the table is keyed by the
/// folded name there, so a plan that spells a path differently from the walk
/// still finds the file the rescue holds.
fn key(path: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        std::borrow::Cow::Owned(checkpoint_fs::ntfs::fold_for_ntfs(path))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

fn parse_digest(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = (nibble(bytes[2 * i])? << 4) | nibble(bytes[2 * i + 1])?;
    }
    Some(out)
}

impl RescueDigests {
    /// A rescue of a directory that held nothing: every path is "created
    /// after the rescue".
    pub fn empty() -> Self {
        Self::default()
    }

    fn row_path(&self, row: &Row) -> &str {
        &self.arena[row.path_at as usize..(row.path_at + row.path_len) as usize]
    }

    /// The table of a FILES payload (the `entries` the capture recorded). A
    /// row that cannot be read is left out, which makes its path unrescued:
    /// refused, never trusted.
    pub fn from_payload(payload: &JsonValue) -> Self {
        let ignore = payload
            .as_object()
            .and_then(|obj| obj.get("ignore"))
            .and_then(JsonValue::as_object)
            .and_then(|obj| {
                let patterns: Vec<String> = obj
                    .get("patterns")?
                    .as_array()?
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if patterns.is_empty() {
                    return None;
                }
                let source = obj
                    .get("source")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
                Some(checkpoint_capture::IgnoreSet::explicit(source, patterns))
            });
        let Some(entries) = payload
            .as_object()
            .and_then(|payload| payload.get("entries"))
            .and_then(JsonValue::as_array)
        else {
            return Self {
                ignore,
                ..Self::empty()
            };
        };
        let mut arena = String::new();
        let mut rows: Vec<Row> = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(row) = entry.as_object() else {
                continue;
            };
            let (Some(path), Some(kind)) = (
                row.get("path").and_then(JsonValue::as_str),
                row.get("kind").and_then(JsonValue::as_str),
            ) else {
                continue;
            };
            let (digest, size, target) = match kind {
                "file" => {
                    let digest = row
                        .get("hash")
                        .and_then(JsonValue::as_str)
                        .and_then(parse_digest);
                    let size = row
                        .get("size")
                        .and_then(JsonValue::as_int)
                        .and_then(|size| u64::try_from(size).ok());
                    match (digest, size) {
                        (Some(digest), Some(size)) => (digest, size, None),
                        _ => continue,
                    }
                }
                "link" => match row.get("target").and_then(JsonValue::as_str) {
                    Some(target) => ([0u8; 32], 0, Some(target)),
                    None => continue,
                },
                _ => continue,
            };
            let path = key(path);
            let before = arena.len();
            let (Ok(path_at), Ok(path_len)) = (u32::try_from(before), u32::try_from(path.len()))
            else {
                continue;
            };
            arena.push_str(&path);
            let (target_at, target_len) = match target {
                None => (0, u32::MAX),
                Some(target) => {
                    let (Ok(at), Ok(len)) =
                        (u32::try_from(arena.len()), u32::try_from(target.len()))
                    else {
                        arena.truncate(before);
                        continue;
                    };
                    arena.push_str(target);
                    (at, len)
                }
            };
            rows.push(Row {
                path_at,
                path_len,
                target_len,
                target_at,
                digest,
                size,
            });
        }
        let path_of =
            |row: &Row| &arena[row.path_at as usize..(row.path_at + row.path_len) as usize];
        rows.sort_unstable_by(|a, b| path_of(a).cmp(path_of(b)));
        rows.shrink_to_fit();
        arena.shrink_to_fit();
        Self {
            arena,
            rows,
            ignore,
        }
    }

    /// Digest a tree as a rescue of it would record it, without keeping a
    /// copy of anything: for a [`crate::RescueSink`] that stands behind a
    /// restore without being a store (tests and tools).
    pub fn scan(root: &Path) -> Result<Self, CheckpointError> {
        struct HashOnly;
        impl checkpoint_capture::CaptureSink for HashOnly {
            fn blob(&mut self, bytes: &[u8]) -> Result<String, CheckpointError> {
                use sha2::Digest;
                use std::fmt::Write;
                let mut hex = String::with_capacity(64);
                for byte in sha2::Sha256::digest(bytes) {
                    let _ = write!(hex, "{byte:02x}");
                }
                Ok(hex)
            }
        }
        let rooted = checkpoint_fs::PlatformRootedDir::open(root)?;
        let outcome = checkpoint_capture::payload::capture_files(
            root,
            &rooted,
            checkpoint_capture::CaptureRequest::default(),
            &mut HashOnly,
            &(),
        )?;
        Ok(Self::from_payload(&outcome.payload))
    }

    /// What the rescue holds at `path`, if anything.
    pub fn get(&self, path: &str) -> Option<RescuedEntry<'_>> {
        let wanted = key(path);
        let at = self
            .rows
            .binary_search_by(|row| self.row_path(row).cmp(wanted.as_ref()))
            .ok()?;
        let row = &self.rows[at];
        Some(if row.target_len == u32::MAX {
            RescuedEntry::File {
                digest: &row.digest,
                size: row.size,
            }
        } else {
            let from = row.target_at as usize;
            RescuedEntry::Link {
                target: &self.arena[from..from + row.target_len as usize],
            }
        })
    }

    /// How many paths the rescue holds.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// True when the rescue's recorded ignore set matches `path` (so a new
    /// rescue with the same ignore set will skip it again).
    pub(crate) fn is_ignored(
        &self,
        path: &str,
        apfs: Option<checkpoint_fs::apfs::ApfsNamePolicy>,
    ) -> bool {
        let Some(ignore) = &self.ignore else {
            return false;
        };
        if let Some(policy) = apfs {
            let scoped = ignore.clone().for_apfs(policy);
            checkpoint_capture::ignore::is_ignored(path, &scoped)
        } else {
            checkpoint_capture::ignore::is_ignored(path, ignore)
        }
    }

    /// On a case-insensitive destination, if the rescue holds a different
    /// spelling of `path` that names the same entry under the destination's
    /// own comparison (APFS on case-insensitive APFS; NTFS fold on other
    /// case-insensitive destinations), return that rescued spelling.
    /// Returns `None` on case-sensitive destinations.
    pub(crate) fn find_case_variant(
        &self,
        path: &str,
        case_insensitive: bool,
        apfs: Option<checkpoint_fs::apfs::ApfsNamePolicy>,
    ) -> Option<&str> {
        if let Some(policy) = apfs {
            if !policy.folds_case() {
                return None;
            }
            return self
                .rows
                .iter()
                .map(|row| self.row_path(row))
                .find(|&candidate| candidate != path && apfs_same_path(policy, candidate, path));
        }
        if !case_insensitive {
            return None;
        }
        let folded = checkpoint_fs::ntfs::fold_for_ntfs(path);
        self.rows
            .iter()
            .map(|row| self.row_path(row))
            .find(|&candidate| {
                candidate != path && checkpoint_fs::ntfs::fold_for_ntfs(candidate) == folded
            })
    }
}

fn apfs_same_path(policy: checkpoint_fs::apfs::ApfsNamePolicy, a: &str, b: &str) -> bool {
    let mut a_parts = a.split('/');
    let mut b_parts = b.split('/');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (Some(ap), Some(bp)) if policy.same_component(ap, bp) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_format::JsonObject;

    fn payload(rows: Vec<JsonObject>) -> JsonValue {
        let mut payload = JsonObject::new();
        payload.set(
            "entries",
            JsonValue::Array(rows.into_iter().map(JsonValue::Object).collect()),
        );
        JsonValue::Object(payload)
    }

    fn file(path: &str, hash: &str, size: i64) -> JsonObject {
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("kind", JsonValue::from("file")),
            ("hash", JsonValue::from(hash)),
            ("size", JsonValue::Int(size)),
        ])
    }

    #[test]
    fn a_file_row_and_a_link_row_are_found_by_path() {
        let hash = "ab".repeat(32);
        let table = RescueDigests::from_payload(&payload(vec![
            file("z/b.txt", &hash, 7),
            JsonObject::from([
                ("path", JsonValue::from("a-link")),
                ("kind", JsonValue::from("link")),
                ("target", JsonValue::from("elsewhere")),
            ]),
            file("a.txt", &hash, 0),
        ]));
        assert_eq!(table.len(), 3);
        assert_eq!(
            table.get("z/b.txt"),
            Some(RescuedEntry::File {
                digest: &[0xab; 32],
                size: 7
            })
        );
        assert_eq!(
            table.get("a-link"),
            Some(RescuedEntry::Link {
                target: "elsewhere"
            })
        );
        assert!(table.get("a.txt").is_some());
        assert!(table.get("missing").is_none());
        assert!(table.get("z/b.tx").is_none());
    }

    /// A row that cannot be read is not trusted and not guessed at: its path
    /// is simply not in the rescue.
    #[test]
    fn a_row_that_cannot_be_read_leaves_its_path_unrescued() {
        let table = RescueDigests::from_payload(&payload(vec![
            file("short-hash", "abcd", 1),
            file("not-hex", &"zz".repeat(32), 1),
            file("negative-size", &"ab".repeat(32), -1),
            JsonObject::from([("path", JsonValue::from("no-kind"))]),
            JsonObject::from([
                ("path", JsonValue::from("link-no-target")),
                ("kind", JsonValue::from("link")),
            ]),
        ]));
        assert!(table.is_empty(), "{table:?}");
        assert!(RescueDigests::from_payload(&JsonValue::Null).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_the_path_is_matched_without_regard_to_case() {
        let table =
            RescueDigests::from_payload(&payload(vec![file("Dir/README.md", &"ab".repeat(32), 1)]));
        assert!(table.get("dir/readme.md").is_some());
    }
}
