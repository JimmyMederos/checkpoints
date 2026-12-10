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
///
/// `path_at`/`path_len` always keep the original rescued spelling; when
/// `case_insensitive` is enabled, `key_at`/`key_len` hold its NTFS-folded
/// lookup key (sharing `path_at`/`path_len` whenever folding is a no-op).
#[derive(Debug, Clone)]
struct Row {
    path_at: u32,
    path_len: u32,
    key_at: u32,
    key_len: u32,
    /// `u32::MAX` marks a file; otherwise the link target's length.
    target_len: u32,
    target_at: u32,
    digest: [u8; 32],
    size: u64,
}

/// The rescue's table, sorted by lookup key for binary search.
#[derive(Debug, Clone, Default)]
pub struct RescueDigests {
    arena: String,
    rows: Vec<Row>,
    ignore: Option<checkpoint_capture::IgnoreSet>,
    case_insensitive: bool,
    resolved_names: std::collections::HashMap<String, String>,
}

/// Key a path under the table's comparison rule: exact on case-sensitive
/// volumes (and on APFS, where bindings resolve every path to its listed
/// spelling), or NTFS-folded on other case-insensitive volumes (Windows NTFS,
/// Linux vfat/exFAT/SMB/ntfs3/casefold ext4; docs/HAZARDS.md H179).
fn key(path: &str, case_insensitive: bool) -> std::borrow::Cow<'_, str> {
    if case_insensitive {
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

    fn row_key(&self, row: &Row) -> &str {
        &self.arena[row.key_at as usize..(row.key_at + row.key_len) as usize]
    }

    /// The table of a FILES payload (the `entries` the capture recorded),
    /// using the host platform's default case rule (`cfg!(windows)`). Callers
    /// with a destination authority should prefer [`Self::from_payload_for`]
    /// so non-APFS case-insensitive volumes on Linux (vfat, exFAT, SMB, ntfs3,
    /// casefold ext4) also match case variants. A row that cannot be read is
    /// left out, which makes its path unrescued: refused, never trusted.
    pub fn from_payload(payload: &JsonValue) -> Self {
        Self::from_payload_for(payload, cfg!(windows))
    }

    /// Like [`Self::from_payload`], with explicit case folding for non-APFS
    /// case-insensitive destinations (`authority.apfs_names().is_none() &&
    /// authority.name_semantics().case_insensitive`; docs/HAZARDS.md H179).
    pub fn from_payload_for(payload: &JsonValue, case_insensitive: bool) -> Self {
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
                case_insensitive,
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
            let before = arena.len();
            let (Ok(path_at), Ok(path_len)) = (u32::try_from(before), u32::try_from(path.len()))
            else {
                continue;
            };
            arena.push_str(path);
            let folded = key(path, case_insensitive);
            let (key_at, key_len) = if folded.as_ref() == path {
                (path_at, path_len)
            } else {
                let (Ok(at), Ok(len)) = (u32::try_from(arena.len()), u32::try_from(folded.len()))
                else {
                    arena.truncate(before);
                    continue;
                };
                arena.push_str(&folded);
                (at, len)
            };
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
                key_at,
                key_len,
                target_len,
                target_at,
                digest,
                size,
            });
        }
        sort_rows(&arena, &mut rows);
        rows.shrink_to_fit();
        arena.shrink_to_fit();
        Self {
            arena,
            rows,
            ignore,
            case_insensitive,
            resolved_names: Default::default(),
        }
    }

    /// The executor witnessed these actual spellings before the capture.
    pub(crate) fn with_resolved_names(mut self, names: Vec<(String, String)>) -> Self {
        self.resolved_names = names
            .into_iter()
            .filter(|(requested, actual)| requested != actual)
            .collect();
        self
    }

    /// Re-key this table for the destination's case rule when a custom
    /// [`crate::RescueSink`] built it with [`Self::from_payload`]. No-op when
    /// the table already matches `case_insensitive`.
    pub(crate) fn with_case_folding(mut self, case_insensitive: bool) -> Self {
        if self.case_insensitive == case_insensitive {
            return self;
        }
        if case_insensitive {
            let mut next_rows = Vec::with_capacity(self.rows.len());
            for mut row in self.rows {
                let orig = &self.arena[row.path_at as usize..(row.path_at + row.path_len) as usize];
                let folded = checkpoint_fs::ntfs::fold_for_ntfs(orig);
                if folded == orig {
                    row.key_at = row.path_at;
                    row.key_len = row.path_len;
                } else {
                    let (Ok(at), Ok(len)) =
                        (u32::try_from(self.arena.len()), u32::try_from(folded.len()))
                    else {
                        continue;
                    };
                    self.arena.push_str(&folded);
                    row.key_at = at;
                    row.key_len = len;
                }
                next_rows.push(row);
            }
            self.rows = next_rows;
        } else {
            for row in &mut self.rows {
                row.key_at = row.path_at;
                row.key_len = row.path_len;
            }
        }
        sort_rows(&self.arena, &mut self.rows);
        self.case_insensitive = case_insensitive;
        self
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
        let case_insensitive = !cfg!(target_os = "macos")
            && !rooted.supports_per_dir_casefold()
            && rooted
                .name_semantics()
                .or(checkpoint_fs::NameSemantics::PLATFORM)
                .is_proven_case_insensitive();
        let outcome = checkpoint_capture::payload::capture_files(
            root,
            &rooted,
            checkpoint_capture::CaptureRequest::default(),
            &mut HashOnly,
            &(),
        )?;
        Ok(Self::from_payload_for(&outcome.payload, case_insensitive))
    }

    /// What the rescue holds at `path`, if anything.
    pub fn get(&self, path: &str) -> Option<RescuedEntry<'_>> {
        let resolved = self.resolved_names.get(path);
        self.lookup(resolved.map_or(path, String::as_str), resolved.is_some())
    }

    /// Verify coverage of an on-disk name already witnessed by the executor.
    pub(crate) fn get_exact(&self, path: &str) -> Option<RescuedEntry<'_>> {
        self.lookup(path, true)
    }

    fn lookup(&self, path: &str, exact: bool) -> Option<RescuedEntry<'_>> {
        let wanted = key(path, self.case_insensitive);
        let start = self
            .rows
            .partition_point(|row| self.row_key(row) < wanted.as_ref());
        let first = self.rows.get(start)?;
        if self.row_key(first) != wanted.as_ref() {
            return None;
        }
        let row = if exact
            || self
                .rows
                .get(start + 1)
                .is_some_and(|next| self.row_key(next) == wanted.as_ref())
        {
            // Multiple rescued entries share this coarse folded key (e.g. `k`
            // and `\u{212A}` on a volume finer than NTFS folding): match only
            // the exact spelling rather than guessing between two distinct files.
            self.rows[start..]
                .iter()
                .take_while(|row| self.row_key(row) == wanted.as_ref())
                .find(|row| self.row_path(row) == path)?
        } else {
            first
        };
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

fn sort_rows(arena: &str, rows: &mut [Row]) {
    let key_of = |row: &Row| &arena[row.key_at as usize..(row.key_at + row.key_len) as usize];
    let path_of = |row: &Row| &arena[row.path_at as usize..(row.path_at + row.path_len) as usize];
    rows.sort_unstable_by(|a, b| (key_of(a), path_of(a)).cmp(&(key_of(b), path_of(b))));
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

    #[test]
    fn folded_lookup_matches_case_variants_when_case_insensitive_off_apfs() {
        let hash_f = "ab".repeat(32);
        let hash_g = "cd".repeat(32);
        let raw = payload(vec![
            file("SUB/f.txt", &hash_f, 7),
            JsonObject::from([
                ("path", JsonValue::from("SUB/ln")),
                ("kind", JsonValue::from("link")),
                ("target", JsonValue::from("elsewhere")),
            ]),
            file("\u{391}\u{3a3}/g.txt", &hash_g, 3),
        ]);

        let folded = RescueDigests::from_payload_for(&raw, true);
        assert_eq!(
            folded.get("Sub/f.txt"),
            Some(RescuedEntry::File {
                digest: &[0xab; 32],
                size: 7,
            })
        );
        assert_eq!(
            folded.get("sub/F.TXT"),
            Some(RescuedEntry::File {
                digest: &[0xab; 32],
                size: 7,
            })
        );
        assert_eq!(
            folded.get("Sub/ln"),
            Some(RescuedEntry::Link {
                target: "elsewhere",
            })
        );
        // NTFS fold pairs final capital sigma with both small sigmas.
        assert_eq!(
            folded.get("\u{3b1}\u{3c3}/g.txt"),
            Some(RescuedEntry::File {
                digest: &[0xcd; 32],
                size: 3,
            })
        );
        assert_eq!(
            folded.get("\u{3b1}\u{3c2}/g.txt"),
            Some(RescuedEntry::File {
                digest: &[0xcd; 32],
                size: 3,
            })
        );
        assert!(folded.get("Sub/missing.txt").is_none());
        // Original spelling stays intact for diagnostics.
        assert_eq!(
            folded.find_case_variant("Sub/f.txt", true, None),
            Some("SUB/f.txt")
        );

        // Re-keying an exact table (e.g. from a custom RescueSink) yields the same matches.
        let converted = RescueDigests::from_payload_for(&raw, false).with_case_folding(true);
        assert_eq!(converted.get("Sub/f.txt"), folded.get("Sub/f.txt"));
        assert_eq!(
            converted.get("\u{3b1}\u{3c2}/g.txt"),
            folded.get("\u{3b1}\u{3c2}/g.txt")
        );
    }

    #[test]
    fn exact_lookup_keeps_case_variants_distinct_when_case_sensitive() {
        let hash_upper = "ab".repeat(32);
        let hash_mixed = "cd".repeat(32);
        let raw = payload(vec![
            file("SUB/f.txt", &hash_upper, 7),
            file("Sub/f.txt", &hash_mixed, 9),
            file("Dir/README.md", &hash_upper, 1),
        ]);

        let exact = RescueDigests::from_payload_for(&raw, false);
        assert_eq!(
            exact.get("SUB/f.txt"),
            Some(RescuedEntry::File {
                digest: &[0xab; 32],
                size: 7,
            })
        );
        assert_eq!(
            exact.get("Sub/f.txt"),
            Some(RescuedEntry::File {
                digest: &[0xcd; 32],
                size: 9,
            })
        );
        assert!(exact.get("sub/f.txt").is_none());
        assert!(exact.get("dir/readme.md").is_none());
        assert!(exact.get("Dir/README.md").is_some());

        // Switching a folded table back to exact restores exact-only matching.
        let round_trip = RescueDigests::from_payload_for(&raw, true).with_case_folding(false);
        assert_eq!(round_trip.get("SUB/f.txt"), exact.get("SUB/f.txt"));
        assert_eq!(round_trip.get("Sub/f.txt"), exact.get("Sub/f.txt"));
        assert!(round_trip.get("dir/readme.md").is_none());
    }

    #[test]
    fn coarse_fold_collision_accepts_only_exact_spelling_and_never_guesses() {
        let hash_k = "11".repeat(32);
        let hash_kelvin = "22".repeat(32);
        let raw = payload(vec![
            file("k", &hash_k, 1),
            file("\u{212A}", &hash_kelvin, 2),
        ]);
        let table = RescueDigests::from_payload_for(&raw, true);
        assert_eq!(
            table.get("k"),
            Some(RescuedEntry::File {
                digest: &[0x11; 32],
                size: 1,
            })
        );
        assert_eq!(
            table.get("\u{212A}"),
            Some(RescuedEntry::File {
                digest: &[0x22; 32],
                size: 2,
            })
        );
        // Neither exact spelling matches `K`, so lookup refuses to guess.
        assert!(table.get("K").is_none());
        let witnessed = table.with_resolved_names(vec![("K".into(), "k".into())]);
        assert_eq!(witnessed.get("K"), witnessed.get_exact("k"));
        assert_ne!(witnessed.get("K"), witnessed.get_exact("\u{212A}"));
    }
}
