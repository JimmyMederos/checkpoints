//! Pack scanning for salvage. Independent of checkpoint-cas by design (this
//! crate re-derives everything from checkpoint-format primitives over bytes
//! read under containment), so the pack format is parsed here again from
//! `docs/STORE-FORMAT.md §11`:
//!
//! ```text
//! header 16   "CKPTPACK" | version u32 = 1 | reserved u32
//! entry       codec u8 = 0 | hash 32 | len u64 | bytes[len]        (repeated)
//! index       count u64 | count x { hash 32 | offset u64 | len u64 | written_at_ms u64 }
//! footer 56   index_offset u64 | count u64 | index_sha256 32 | "CKPTPEND"
//! ```
//!
//! LENIENT: when the footer and index load and check out, the index says
//! where each object is. When anything about them is wrong (torn footer,
//! failing checksum, bad ordering) the pack is reported damaged and its
//! entries are WALKED from the header instead: each entry carries its own
//! hash and length, and every entry whose bytes rehash to the hash in its
//! header is kept. Either way each object is rehashed; a pack never makes
//! bytes authentic.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;

use checkpoint_format::sha256_hex;
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::RootedDir;

use crate::scan::{BlobScan, CAS_OBJECT_BUDGET};
use crate::verdict::{classify_error, State};

const MAGIC: &[u8; 8] = b"CKPTPACK";
const FOOTER_MAGIC: &[u8; 8] = b"CKPTPEND";
const HEADER_LEN: u64 = 16;
const ENTRY_HEADER_LEN: u64 = 41;
const ROW_LEN: usize = 56;
const FOOTER_LEN: u64 = 56;

/// Where an authentic packed object's bytes sit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedSource {
    /// Store-relative path of the pack file.
    pub rel_path: String,
    /// Offset of the object bytes (past the entry header).
    pub offset: u64,
    pub len: u64,
}

/// What the pack scan found.
#[derive(Debug, Default)]
pub struct PackScan {
    /// One row per packed object (plus one per damaged/unreadable pack).
    pub blobs: Vec<BlobScan>,
    /// First authentic location of each packed hash.
    pub sources: BTreeMap<String, PackedSource>,
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        match file.seek_read(&mut buf[done..], offset)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => {
                done += n;
                offset += n as u64;
            }
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(_file: &File, _buf: &mut [u8], _offset: u64) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// Read `len` bytes at `offset` of the pack at `rel`, through the rooted
/// no-follow open. `Ok(None)`: the pack is gone.
pub fn read_packed<D: DirHandle>(
    root: &RootedDir<D>,
    rel: &str,
    offset: u64,
    len: u64,
    cap: u64,
) -> Result<Option<Vec<u8>>, String> {
    if len > cap {
        return Err("the packed object is over the read budget".to_string());
    }
    let file = match root.open_regular_file(rel) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        Err(error) => return Err(error.code.to_string()),
    };
    read_range(&file, offset, len)
        .map(Some)
        .map_err(|e| e.to_string())
}

fn read_range(file: &File, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let file_len = file.metadata()?.len();
    if offset.checked_add(len).is_none_or(|end| end > file_len) {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "pack range lies outside the file",
        ));
    }
    let len = usize::try_from(len).map_err(io::Error::other)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(io::Error::other)?;
    bytes.resize(len, 0);
    read_exact_at(file, &mut bytes, offset)?;
    Ok(bytes)
}

struct Entry {
    hash: String,
    offset: u64,
    len: u64,
}

enum Located {
    /// Strict index loaded.
    Indexed(Vec<Entry>),
    /// The index could not be trusted; entries walked from the header.
    Walked(Vec<Entry>, String),
    /// Not a pack at all (bad header) or unreadable.
    Nothing(State),
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn le64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"))
}

/// The strict path: footer, checksum, ordering, ranges. `Err(reason)` on
/// any disagreement.
fn load_index(file: &File, name_stem: &str) -> Result<Vec<Entry>, String> {
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    if len < HEADER_LEN + 8 + FOOTER_LEN {
        return Err("too short to hold a footer".into());
    }
    let footer_at = len - FOOTER_LEN;
    let mut footer = [0u8; FOOTER_LEN as usize];
    read_exact_at(file, &mut footer, footer_at).map_err(|e| e.to_string())?;
    if &footer[48..56] != FOOTER_MAGIC {
        return Err("bad footer magic".into());
    }
    let index_offset = le64(&footer[0..8]);
    let count = le64(&footer[8..16]);
    if index_offset < HEADER_LEN || index_offset > footer_at {
        return Err("index offset outside the file".into());
    }
    let index_len = footer_at - index_offset;
    if count
        .checked_mul(ROW_LEN as u64)
        .and_then(|n| n.checked_add(8))
        != Some(index_len)
    {
        return Err("index length disagrees with the count".into());
    }
    let index = read_range(file, index_offset, index_len).map_err(|e| e.to_string())?;
    let digest = sha256_hex(&index);
    if hex(&footer[16..48]) != digest {
        return Err("index checksum mismatch".into());
    }
    if digest != name_stem {
        return Err("file name does not match the index checksum".into());
    }
    if le64(&index[0..8]) != count {
        return Err("index count disagrees with the footer".into());
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(count as usize);
    let mut previous: Option<&[u8]> = None;
    for at in 0..count as usize {
        let row = &index[8 + at * ROW_LEN..8 + (at + 1) * ROW_LEN];
        if previous.is_some_and(|p| p >= &row[0..32]) {
            return Err("index not strictly sorted".into());
        }
        previous = Some(&row[0..32]);
        let offset = le64(&row[32..40]);
        let elen = le64(&row[40..48]);
        let end = offset
            .checked_add(ENTRY_HEADER_LEN)
            .and_then(|n| n.checked_add(elen));
        match end {
            Some(end) if offset >= HEADER_LEN && end <= index_offset => {}
            _ => return Err("an entry range lies outside the entry region".into()),
        }
        entries.push(Entry {
            hash: hex(&row[0..32]),
            offset: offset + ENTRY_HEADER_LEN,
            len: elen,
        });
    }
    entries.sort_by_key(|e| e.offset);
    Ok(entries)
}

/// The lenient path: walk entries from the header; stop at the first thing
/// that is not a plausible entry.
fn walk_entries(file: &File, cap: u64) -> Result<Vec<Entry>, io::Error> {
    let file_len = file.metadata()?.len();
    let mut offset = HEADER_LEN;
    let mut entries = Vec::new();
    while offset + ENTRY_HEADER_LEN <= file_len {
        let mut header = [0u8; ENTRY_HEADER_LEN as usize];
        read_exact_at(file, &mut header, offset)?;
        if header[0] != 0 {
            break;
        }
        let len = le64(&header[33..41]);
        let end = match (offset + ENTRY_HEADER_LEN).checked_add(len) {
            Some(end) if len <= cap && end <= file_len => end,
            _ => break,
        };
        entries.push(Entry {
            hash: hex(&header[1..33]),
            offset: offset + ENTRY_HEADER_LEN,
            len,
        });
        offset = end;
    }
    Ok(entries)
}

fn locate(file: &File, stem: &str, cap: u64) -> Located {
    let mut header = [0u8; HEADER_LEN as usize];
    if let Err(error) = read_exact_at(file, &mut header, 0) {
        return Located::Nothing(State::Damaged {
            code: "cas/pack-unreadable".to_string(),
            detail: format!("the pack header could not be read: {error}"),
        });
    }
    if &header[..8] != MAGIC || u32::from_le_bytes(header[8..12].try_into().unwrap()) != 1 {
        return Located::Nothing(State::Damaged {
            code: "cas/pack-unreadable".to_string(),
            detail: "not a version-1 pack (bad header)".to_string(),
        });
    }
    match load_index(file, stem) {
        Ok(entries) => Located::Indexed(entries),
        Err(reason) => match walk_entries(file, cap) {
            Ok(entries) => Located::Walked(entries, reason),
            Err(error) => Located::Nothing(State::Damaged {
                code: "cas/pack-unreadable".to_string(),
                detail: format!("{reason}; and the entries could not be walked: {error}"),
            }),
        },
    }
}

/// Scan `objects/pack/`: one [`BlobScan`] row per object found in a pack,
/// plus one row for each pack whose index could not be trusted.
pub fn scan_packs<D: DirHandle>(root: &RootedDir<D>, policy: &BudgetPolicy) -> PackScan {
    let mut scan = PackScan::default();
    let entries = match root.read_dir("objects/pack") {
        Ok(Some(entries)) => entries,
        Ok(None) => return scan,
        Err(error) => {
            scan.blobs.push(BlobScan {
                filed_hash: None,
                state: classify_error(&error),
                actual_hash: None,
                bytes: 0,
                misplaced: false,
                rel_path: "objects/pack".to_string(),
            });
            return scan;
        }
    };
    let cap = policy.apply(CAS_OBJECT_BUDGET).bytes;
    let mut names: Vec<String> = entries
        .iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    for file_name in names {
        // A misplaced pack can still carry recoverable bytes. Its name
        // will fail index validation and the independent entry walk can
        // recover blobs whose contents authenticate.
        let Some(stem) = file_name.strip_suffix(".pack") else {
            continue;
        };
        let rel = format!("objects/pack/{file_name}");
        let file = match root.open_regular_file(&rel) {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(error) => {
                scan.blobs.push(BlobScan {
                    filed_hash: None,
                    state: classify_error(&error),
                    actual_hash: None,
                    bytes: 0,
                    misplaced: false,
                    rel_path: rel,
                });
                continue;
            }
        };
        let entries = match locate(&file, stem, cap) {
            Located::Indexed(entries) => entries,
            Located::Walked(entries, reason) => {
                scan.blobs.push(BlobScan {
                    filed_hash: None,
                    state: State::Damaged {
                        code: "cas/pack-index-damaged".to_string(),
                        detail: format!(
                            "{reason}; {} entr{} recovered by walking the pack",
                            entries.len(),
                            if entries.len() == 1 { "y" } else { "ies" }
                        ),
                    },
                    actual_hash: None,
                    bytes: 0,
                    misplaced: false,
                    rel_path: rel.clone(),
                });
                entries
            }
            Located::Nothing(state) => {
                scan.blobs.push(BlobScan {
                    filed_hash: None,
                    state,
                    actual_hash: None,
                    bytes: 0,
                    misplaced: false,
                    rel_path: rel,
                });
                continue;
            }
        };
        for entry in entries {
            if entry.len > cap {
                scan.blobs.push(BlobScan {
                    filed_hash: Some(entry.hash),
                    state: State::Unreadable {
                        code: "fs/budget-exceeded".to_string(),
                        detail: "the packed object is over the read budget".to_string(),
                    },
                    actual_hash: None,
                    bytes: entry.len,
                    misplaced: false,
                    rel_path: rel.clone(),
                });
                continue;
            }
            let bytes = match read_range(&file, entry.offset, entry.len) {
                Ok(bytes) => bytes,
                Err(error) => {
                    scan.blobs.push(BlobScan {
                        filed_hash: Some(entry.hash),
                        state: State::Unreadable {
                            code: "EIO".to_string(),
                            detail: format!("the packed bytes could not be read: {error}"),
                        },
                        actual_hash: None,
                        bytes: entry.len,
                        misplaced: false,
                        rel_path: rel.clone(),
                    });
                    continue;
                }
            };
            let actual = sha256_hex(&bytes);
            let authentic = actual == entry.hash;
            if authentic {
                scan.sources
                    .entry(entry.hash.clone())
                    .or_insert(PackedSource {
                        rel_path: rel.clone(),
                        offset: entry.offset,
                        len: entry.len,
                    });
            }
            scan.blobs.push(BlobScan {
                filed_hash: Some(entry.hash.clone()),
                state: if authentic {
                    State::Authentic
                } else {
                    State::Damaged {
                        code: "cas/corrupt-object".to_string(),
                        detail: format!(
                            "object {} failed verification in {rel} (bytes hash to {actual}); the read-only recovery scan never serves these bytes",
                            entry.hash
                        ),
                    }
                },
                actual_hash: Some(actual),
                bytes: entry.len,
                misplaced: false,
                rel_path: rel.clone(),
            });
        }
    }
    scan
}

#[cfg(test)]
mod walk_tests {
    use super::*;
    use std::io::Write;

    /// An entry header whose length field is near `u64::MAX` ends the
    /// lenient walk; computing its end never overflows.
    #[test]
    fn an_entry_length_near_the_top_of_u64_stops_the_walk() {
        let dir = std::env::temp_dir().join(format!("ckpt-salvage-walk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = checkpoint_testdir::TestDir::adopt(dir.clone());
        let path = dir.join("p.pack");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&[0u8; 8]);
        let mut header = [0u8; ENTRY_HEADER_LEN as usize];
        header[33..41].copy_from_slice(&(u64::MAX - 8).to_le_bytes());
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&[0u8; 64]);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        let file = File::open(&path).unwrap();
        let entries = walk_entries(&file, u64::MAX).unwrap();
        assert!(entries.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
