//! Packed-object reads for recover. An INDEPENDENT implementation of the
//! pack format (docs/STORE-FORMAT.md §11): this crate deliberately shares no pack code
//! with checkpoint-cas or checkpoint-store, so a bug there cannot hide
//! behind a recover that trusts the same parser.
//!
//! Format (little-endian): a 16-byte header (`CKPTPACK`, version u32 = 1,
//! reserved u32), entries (`codec u8 = 0 | hash 32 | len u64 | bytes`), a
//! sorted index (`count u64`, then `count` rows of `hash 32 | offset u64 |
//! len u64 | written_at_ms u64`) and a 56-byte footer (`index_offset u64 |
//! count u64 | index_sha256 32 | CKPTPEND`). A pack is named by the hex
//! sha256 of its index section. Every read rehashes: a pack proves where an
//! object is, never that it is intact.

use std::fs::File;
use std::io;

use checkpoint_format::sha256_hex;
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::RootedDir;

const HEADER_LEN: u64 = 16;
const ENTRY_HEADER_LEN: u64 = 41;
const ROW_LEN: usize = 56;
const FOOTER_LEN: u64 = 56;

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

fn le64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"))
}

fn unhex(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = (digit(bytes[2 * i])? << 4) | digit(bytes[2 * i + 1])?;
    }
    Some(out)
}

/// One strictly validated pack: its handle and its index rows.
pub struct LoadedPack {
    file: File,
    index_offset: u64,
    /// `count` rows of `ROW_LEN` bytes, sorted by hash.
    rows: Vec<u8>,
}

impl LoadedPack {
    fn load(file: File, stem: &str) -> Option<LoadedPack> {
        let len = file.metadata().ok()?.len();
        if len < HEADER_LEN + 8 + FOOTER_LEN {
            return None;
        }
        let mut header = [0u8; HEADER_LEN as usize];
        read_exact_at(&file, &mut header, 0).ok()?;
        if &header[..8] != b"CKPTPACK"
            || u32::from_le_bytes(header[8..12].try_into().expect("4 bytes")) != 1
        {
            return None;
        }
        let footer_at = len - FOOTER_LEN;
        let mut footer = [0u8; FOOTER_LEN as usize];
        read_exact_at(&file, &mut footer, footer_at).ok()?;
        if &footer[48..56] != b"CKPTPEND" {
            return None;
        }
        let index_offset = le64(&footer[0..8]);
        let count = le64(&footer[8..16]);
        if index_offset < HEADER_LEN || index_offset > footer_at {
            return None;
        }
        let index_len = footer_at - index_offset;
        if count.checked_mul(ROW_LEN as u64)?.checked_add(8)? != index_len {
            return None;
        }
        let index = read_range(&file, index_offset, index_len).ok()?;
        let digest = sha256_hex(&index);
        if unhex(&digest)? != footer[16..48] || digest != stem || le64(&index[0..8]) != count {
            return None;
        }
        let mut rows = index;
        rows.drain(..8);
        // Strictly sorted, every range inside the entry region.
        let mut previous: Option<&[u8]> = None;
        for at in 0..count as usize {
            let row = &rows[at * ROW_LEN..(at + 1) * ROW_LEN];
            if previous.is_some_and(|p| p >= &row[0..32]) {
                return None;
            }
            previous = Some(&row[0..32]);
            let end = le64(&row[32..40])
                .checked_add(ENTRY_HEADER_LEN)?
                .checked_add(le64(&row[40..48]))?;
            if le64(&row[32..40]) < HEADER_LEN || end > index_offset {
                return None;
            }
        }
        Some(LoadedPack {
            file,
            index_offset,
            rows,
        })
    }

    /// `(offset, len)` of the entry for `hash`, by binary search.
    fn find(&self, hash: &[u8; 32]) -> Option<(u64, u64)> {
        let count = self.rows.len() / ROW_LEN;
        let (mut lo, mut hi) = (0usize, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let row = &self.rows[mid * ROW_LEN..(mid + 1) * ROW_LEN];
            match row[0..32].cmp(&hash[..]) {
                std::cmp::Ordering::Equal => return Some((le64(&row[32..40]), le64(&row[40..48]))),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        None
    }
}

/// Every strictly valid pack under `objects/pack/`. A pack that does not
/// load is simply not consulted (recover never invents bytes).
pub fn load_packs<D: DirHandle>(root: &RootedDir<D>) -> Vec<LoadedPack> {
    let Ok(Some(entries)) = root.read_dir("objects/pack") else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut packs = Vec::new();
    for name in names {
        let Some(stem) = name.strip_suffix(".pack") else {
            continue;
        };
        if unhex(stem).is_none() {
            continue;
        }
        let Ok(Some(file)) = root.open_regular_file(&format!("objects/pack/{name}")) else {
            continue;
        };
        if let Some(pack) = LoadedPack::load(file, stem) {
            packs.push(pack);
        }
    }
    packs
}

/// What the packs say about one object.
pub enum Packed {
    /// In no pack.
    NotFound,
    /// Found and the bytes hash to the address.
    Found(Vec<u8>),
    /// Found, but the stored bytes are not the object (what they hash to).
    Corrupt(String),
    /// Found, but larger than the caller's read budget.
    TooLarge(u64),
}

/// Look `hash` up in `packs`; the first copy that verifies wins.
pub fn read_packed(packs: &[LoadedPack], hash: &str, cap: u64) -> Packed {
    let Some(raw) = unhex(hash) else {
        return Packed::NotFound;
    };
    let mut outcome = Packed::NotFound;
    for pack in packs {
        let Some((offset, len)) = pack.find(&raw) else {
            continue;
        };
        if len > cap {
            outcome = Packed::TooLarge(len);
            continue;
        }
        let mut header = [0u8; ENTRY_HEADER_LEN as usize];
        if read_exact_at(&pack.file, &mut header, offset).is_err()
            || header[0] != 0
            || header[1..33] != raw
            || le64(&header[33..41]) != len
            || offset
                .checked_add(ENTRY_HEADER_LEN)
                .and_then(|start| start.checked_add(len))
                .is_none_or(|end| end > pack.index_offset)
        {
            outcome = Packed::Corrupt("(entry header disagrees with the index)".to_string());
            continue;
        }
        let bytes = match read_range(&pack.file, offset + ENTRY_HEADER_LEN, len) {
            Ok(bytes) => bytes,
            Err(error) => {
                outcome = Packed::Corrupt(format!("(unreadable: {error})"));
                continue;
            }
        };
        let actual = sha256_hex(&bytes);
        if actual == hash {
            return Packed::Found(bytes);
        }
        outcome = Packed::Corrupt(actual);
    }
    outcome
}
