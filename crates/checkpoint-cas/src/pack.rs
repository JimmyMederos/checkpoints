//! Pack file format v1 (see `docs/STORE-FORMAT.md §11`): the on-disk
//! layout, the encoders the writer uses, the strict index loader, and the
//! in-memory [`PackSet`] the readers and the batch writer share.
//!
//! ```text
//! header   16   b"CKPTPACK" | version u32 = 1 | reserved u32 = 0
//! entries       codec u8 = 0 | hash 32 | len u64 | bytes[len]        (repeated)
//! index         count u64 | count x { hash 32 | offset u64 | len u64 | written_at_ms u64 }
//!               sorted ascending by hash, unique
//! footer   56   index_offset u64 | count u64 | index_sha256 32 | b"CKPTPEND"
//! ```
//!
//! All integers are little-endian. A pack's file name is
//! `<hex sha256 of the index section>.pack`. Loading a pack reads the
//! footer and the index only and verifies the index checksum; the bytes of
//! an entry are rehashed on every read, never trusted.
//!
//! No `mmap` and no unsafe: positional reads (`pread` on unix, `seek_read`
//! on Windows) against file handles kept open for the life of the set.

use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasherDefault, Hasher};
use std::io;
use std::sync::Arc;

use checkpoint_format::sha256_hex;

pub const PACK_MAGIC: [u8; 8] = *b"CKPTPACK";
pub const FOOTER_MAGIC: [u8; 8] = *b"CKPTPEND";
pub const PACK_VERSION: u32 = 1;
pub const HEADER_LEN: u64 = 16;
/// codec u8 + hash 32 + len u64.
pub const ENTRY_HEADER_LEN: u64 = 41;
pub const INDEX_ROW_LEN: usize = 56;
pub const FOOTER_LEN: u64 = 56;
pub const CODEC_RAW: u8 = 0;
/// Objects strictly smaller than this go to packs; larger ones stay loose.
pub const PACK_OBJECT_LIMIT: u64 = 1024 * 1024;
/// A writer rolls to a new pack once the current one would exceed this.
pub const PACK_TARGET_BYTES: u64 = 256 * 1024 * 1024;
/// A writer also rolls to a new pack once the current one reaches this many
/// entries, keeping every new pack's index bounded (~14 MiB) even for tiny blobs.
pub const PACK_MAX_ENTRIES: usize = 256 * 1024;
/// Merge small packs once the store holds more than this many.
pub const PACK_MERGE_TRIGGER: usize = 16;
/// Upper bound on a pack index section: derived with headroom above the
/// largest index any past 256 MiB body-only writer could have emitted
/// (`floor(256 MiB / 41) + 1` entries ≈ 350 MiB). Unverified files allocate
/// nothing because [`PackIndex::read`] streams the index checksum in fixed
/// chunks before allocating `entries`.
pub const MAX_INDEX_BYTES: u64 = 512 * 1024 * 1024;
/// Store-relative directory holding finished packs.
pub const PACK_DIR: &str = "objects/pack";

/// A raw (binary) sha256.
pub type RawHash = [u8; 32];

/// `HashMap` keyed by a content hash: the key is already uniformly random,
/// so its first eight bytes are the hash (no SipHash).
#[derive(Default, Clone, Copy)]
pub struct PrefixHasher(u64);

impl Hasher for PrefixHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut word = [0u8; 8];
        let n = bytes.len().min(8);
        word[..n].copy_from_slice(&bytes[..n]);
        self.0 = u64::from_le_bytes(word);
    }
    // The array impl writes a length prefix first; ignore it.
    fn write_usize(&mut self, _: usize) {}
}

pub type HashKeyed<V> = HashMap<RawHash, V, BuildHasherDefault<PrefixHasher>>;

/// `[0-9a-f]{64}` to raw bytes; `None` for anything else.
pub fn raw_from_hex(hex: &str) -> Option<RawHash> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = nibble(bytes[2 * i])?;
        let lo = nibble(bytes[2 * i + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

pub fn hex_from_raw(raw: &RawHash) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in raw {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

/// One index row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexEntry {
    pub hash: RawHash,
    /// Offset of the entry's codec byte.
    pub offset: u64,
    /// Stored (== object) length.
    pub len: u64,
    pub written_at_ms: u64,
}

impl IndexEntry {
    /// Offset of the object bytes (past the entry header).
    pub fn data_offset(&self) -> u64 {
        self.offset + ENTRY_HEADER_LEN
    }
}

/// Why a pack could not be used. Never means "the object is absent".
#[derive(Debug)]
pub enum PackError {
    Io(io::Error),
    Unsupported(u32),
    Malformed(String),
}

impl PackError {
    pub fn cause(&self) -> UnreadablePackCause {
        match self {
            PackError::Io(_) => UnreadablePackCause::Io,
            PackError::Unsupported(_) => UnreadablePackCause::Unsupported,
            PackError::Malformed(_) => UnreadablePackCause::Malformed,
        }
    }
}

impl std::fmt::Display for PackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PackError::Io(error) => write!(f, "i/o error: {error}"),
            PackError::Unsupported(version) => write!(f, "unsupported pack version {version}"),
            PackError::Malformed(reason) => write!(f, "{reason}"),
        }
    }
}

impl From<io::Error> for PackError {
    fn from(error: io::Error) -> Self {
        PackError::Io(error)
    }
}

fn malformed(reason: impl Into<String>) -> PackError {
    PackError::Malformed(reason.into())
}

pub fn encode_header() -> [u8; HEADER_LEN as usize] {
    let mut out = [0u8; HEADER_LEN as usize];
    out[..8].copy_from_slice(&PACK_MAGIC);
    out[8..12].copy_from_slice(&PACK_VERSION.to_le_bytes());
    out
}

pub fn encode_entry_header(hash: &RawHash, len: u64) -> [u8; ENTRY_HEADER_LEN as usize] {
    let mut out = [0u8; ENTRY_HEADER_LEN as usize];
    out[0] = CODEC_RAW;
    out[1..33].copy_from_slice(hash);
    out[33..41].copy_from_slice(&len.to_le_bytes());
    out
}

/// The index section plus footer, ready to append at `index_offset`, and the
/// pack's name.
pub struct EncodedTail {
    pub bytes: Vec<u8>,
    pub name: String,
    pub count: u64,
}

/// Sort `entries` by hash, drop duplicate hashes (first offset wins, the
/// OLDEST `written_at_ms` is kept) and encode index + footer.
pub fn encode_tail(entries: &mut Vec<IndexEntry>, index_offset: u64) -> EncodedTail {
    entries.sort_unstable_by(|a, b| a.hash.cmp(&b.hash).then(a.offset.cmp(&b.offset)));
    let mut unique: Vec<IndexEntry> = Vec::with_capacity(entries.len());
    for entry in entries.iter() {
        match unique.last_mut() {
            Some(last) if last.hash == entry.hash => {
                last.written_at_ms = last.written_at_ms.min(entry.written_at_ms);
            }
            _ => unique.push(*entry),
        }
    }
    *entries = unique;
    let count = entries.len() as u64;
    let mut index = Vec::with_capacity(8 + INDEX_ROW_LEN * entries.len() + FOOTER_LEN as usize);
    index.extend_from_slice(&count.to_le_bytes());
    for entry in entries.iter() {
        index.extend_from_slice(&entry.hash);
        index.extend_from_slice(&entry.offset.to_le_bytes());
        index.extend_from_slice(&entry.len.to_le_bytes());
        index.extend_from_slice(&entry.written_at_ms.to_le_bytes());
    }
    let digest = sha256_hex(&index);
    let raw = raw_from_hex(&digest).expect("sha256_hex is 64 lowercase hex");
    index.extend_from_slice(&index_offset.to_le_bytes());
    index.extend_from_slice(&count.to_le_bytes());
    index.extend_from_slice(&raw);
    index.extend_from_slice(&FOOTER_MAGIC);
    EncodedTail {
        bytes: index,
        name: digest,
        count,
    }
}

/// Bound a packed entry's allocation length in `u64` before converting to
/// `usize` so a 4 GiB+ entry cannot truncate to zero on 32-bit targets.
pub fn checked_entry_alloc_len(len: u64, max_addr: u64) -> io::Result<usize> {
    if len > max_addr {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("pack entry length {len} exceeds addressable limit {max_addr}"),
        ));
    }
    usize::try_from(len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("pack entry length {len} exceeds addressable memory"),
        )
    })
}

/// Compute the next streaming read chunk size without truncating `remaining`
/// to `usize` first (avoiding a zero-length chunk when `remaining >= 4 GiB`
/// on 32-bit targets).
pub fn verify_chunk_len(remaining: u64, buf_len: usize) -> usize {
    remaining.min(buf_len as u64) as usize
}

/// Positional read of exactly `buf.len()` bytes at `offset`.
#[cfg(unix)]
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
pub fn read_exact_at(file: &File, buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        match file.seek_read(&mut buf[done..], offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                done += n;
                offset += n as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn read_exact_at(_file: &File, _buf: &mut [u8], _offset: u64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "positional reads are unavailable on this platform",
    ))
}

/// A validated pack index.
#[derive(Debug, Clone)]
pub struct PackIndex {
    /// Sorted ascending by hash, unique.
    pub entries: Vec<IndexEntry>,
    /// Lowercase hex sha256 of the index section: the pack's name.
    pub name: String,
    pub index_offset: u64,
    pub file_len: u64,
}

impl PackIndex {
    /// Strict load: header magic, footer, index checksum, sorted/unique,
    /// every entry range inside `[16, index_offset)`.
    pub fn read(file: &File) -> Result<PackIndex, PackError> {
        let file_len = file.metadata()?.len();
        if file_len < HEADER_LEN + 8 + FOOTER_LEN {
            return Err(malformed("file is too short to be a pack"));
        }
        let mut header = [0u8; HEADER_LEN as usize];
        read_exact_at(file, &mut header, 0)?;
        if header[..8] != PACK_MAGIC {
            return Err(malformed("bad header magic"));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().expect("4 bytes"));
        if version > PACK_VERSION {
            return Err(PackError::Unsupported(version));
        }
        if version != PACK_VERSION {
            return Err(malformed(format!("unsupported pack version {version}")));
        }
        let footer_at = file_len - FOOTER_LEN;
        let mut footer = [0u8; FOOTER_LEN as usize];
        read_exact_at(file, &mut footer, footer_at)?;
        if footer[48..56] != FOOTER_MAGIC {
            return Err(malformed("bad footer magic (torn or unfinished pack)"));
        }
        let index_offset = u64::from_le_bytes(footer[0..8].try_into().expect("8 bytes"));
        let count = u64::from_le_bytes(footer[8..16].try_into().expect("8 bytes"));
        let claimed_sha: RawHash = footer[16..48].try_into().expect("32 bytes");
        if index_offset < HEADER_LEN || index_offset > footer_at {
            return Err(malformed("index offset outside the file"));
        }
        let entry_region = index_offset - HEADER_LEN;
        if count
            .checked_mul(ENTRY_HEADER_LEN)
            .is_none_or(|min_entries| min_entries > entry_region)
        {
            return Err(malformed("index count exceeds the entry region"));
        }
        let index_len = footer_at - index_offset;
        if count
            .checked_mul(INDEX_ROW_LEN as u64)
            .and_then(|rows| rows.checked_add(8))
            != Some(index_len)
        {
            return Err(malformed("index length disagrees with the entry count"));
        }
        if index_len > MAX_INDEX_BYTES {
            return Err(malformed("index length exceeds maximum bound"));
        }
        let entry_count = usize::try_from(count)
            .map_err(|_| malformed("index count exceeds addressable memory"))?;
        // Pass 1: stream-verify the index checksum and count prefix in fixed
        // chunks before allocating `entries`, so crafted files allocate nothing.
        let mut count_bytes = [0u8; 8];
        read_exact_at(file, &mut count_bytes, index_offset)?;
        let mut hasher = checkpoint_format::Sha256::new();
        hasher.update(count_bytes);
        let mut hash_buf = [0u8; 64 * 1024];
        let mut hash_rem = index_len - 8;
        let mut hash_off = index_offset + 8;
        while hash_rem > 0 {
            let chunk = verify_chunk_len(hash_rem, hash_buf.len());
            if chunk == 0 {
                return Err(malformed("truncated pack index read"));
            }
            read_exact_at(file, &mut hash_buf[..chunk], hash_off)?;
            hasher.update(&hash_buf[..chunk]);
            hash_rem -= chunk as u64;
            hash_off += chunk as u64;
        }
        let digest_raw = hasher.finalize();
        if digest_raw != claimed_sha {
            return Err(malformed("index checksum mismatch"));
        }
        if u64::from_le_bytes(count_bytes) != count {
            return Err(malformed("index count disagrees with the footer"));
        }
        let digest = hex_from_raw(&digest_raw);
        // Pass 2: decode verified rows in fixed chunks without allocating a
        // duplicate raw-byte copy of the whole index.
        const ROWS_PER_CHUNK: usize = 1024;
        let mut row_buf = vec![0u8; ROWS_PER_CHUNK * INDEX_ROW_LEN];
        let mut entries: Vec<IndexEntry> = Vec::with_capacity(entry_count);
        let mut decoded = 0usize;
        let mut row_off = index_offset + 8;
        while decoded < entry_count {
            let batch = (entry_count - decoded).min(ROWS_PER_CHUNK);
            let bytes = batch * INDEX_ROW_LEN;
            read_exact_at(file, &mut row_buf[..bytes], row_off)?;
            for at in 0..batch {
                let row = &row_buf[at * INDEX_ROW_LEN..(at + 1) * INDEX_ROW_LEN];
                let entry = IndexEntry {
                    hash: row[0..32].try_into().expect("32 bytes"),
                    offset: u64::from_le_bytes(row[32..40].try_into().expect("8 bytes")),
                    len: u64::from_le_bytes(row[40..48].try_into().expect("8 bytes")),
                    written_at_ms: u64::from_le_bytes(row[48..56].try_into().expect("8 bytes")),
                };
                if let Some(previous) = entries.last() {
                    if previous.hash >= entry.hash {
                        return Err(malformed("index is not strictly sorted by hash"));
                    }
                }
                let end = entry
                    .offset
                    .checked_add(ENTRY_HEADER_LEN)
                    .and_then(|n| n.checked_add(entry.len));
                match end {
                    Some(end) if entry.offset >= HEADER_LEN && end <= index_offset => {}
                    _ => return Err(malformed("an entry range lies outside the entry region")),
                }
                entries.push(entry);
            }
            decoded += batch;
            row_off += bytes as u64;
        }
        Ok(PackIndex {
            entries,
            name: digest,
            index_offset,
            file_len,
        })
    }

    pub fn find(&self, hash: &RawHash) -> Option<&IndexEntry> {
        self.entries
            .binary_search_by(|entry| entry.hash.cmp(hash))
            .ok()
            .map(|i| &self.entries[i])
    }
}

/// An open pack: handle plus validated index.
#[derive(Debug)]
pub struct PackFile {
    pub name: String,
    pub file: File,
    pub index: PackIndex,
}

impl PackFile {
    pub fn open(name: String, file: File) -> Result<PackFile, PackError> {
        let index = PackIndex::read(&file)?;
        if index.name != name {
            return Err(malformed(format!(
                "file name does not match its index checksum {}",
                index.name
            )));
        }
        Ok(PackFile { name, file, index })
    }

    /// The object bytes of `entry` (NOT rehashed; callers rehash).
    pub fn read_entry(&self, entry: &IndexEntry) -> io::Result<Vec<u8>> {
        let available = self.index.index_offset.saturating_sub(entry.data_offset());
        if entry.len > available {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "pack entry length {} exceeds available entry region ({available} bytes)",
                    entry.len
                ),
            ));
        }
        let len = checked_entry_alloc_len(entry.len, usize::MAX as u64)?;
        let mut buf = vec![0u8; len];
        read_exact_at(&self.file, &mut buf, entry.data_offset())?;
        Ok(buf)
    }

    /// The entry header as stored, for consistency checks.
    pub fn read_entry_header(
        &self,
        entry: &IndexEntry,
    ) -> io::Result<[u8; ENTRY_HEADER_LEN as usize]> {
        let mut buf = [0u8; ENTRY_HEADER_LEN as usize];
        read_exact_at(&self.file, &mut buf, entry.offset)?;
        Ok(buf)
    }

    /// Verify one entry's stored header and stream-hash its payload bytes
    /// against its index row using a fixed-size buffer (no whole-payload
    /// allocation).
    pub fn verify_entry(&self, entry: &IndexEntry) -> Result<(), PackError> {
        let expected = encode_entry_header(&entry.hash, entry.len);
        let found = self.read_entry_header(entry)?;
        if found != expected {
            return Err(malformed(format!(
                "entry {} header disagrees with the index",
                hex_from_raw(&entry.hash)
            )));
        }
        let mut hasher = checkpoint_format::Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut remaining = entry.len;
        let mut offset = entry.data_offset();
        while remaining > 0 {
            let chunk = verify_chunk_len(remaining, buf.len());
            if chunk == 0 {
                return Err(malformed("truncated pack entry read"));
            }
            read_exact_at(&self.file, &mut buf[..chunk], offset)?;
            hasher.update(&buf[..chunk]);
            remaining -= chunk as u64;
            offset += chunk as u64;
        }
        let digest = hasher.finalize();
        if digest != entry.hash {
            return Err(malformed(format!(
                "entry {} payload hashes to {}",
                hex_from_raw(&entry.hash),
                hex_from_raw(&digest)
            )));
        }
        Ok(())
    }

    /// Verify one entry's stored header and payload bytes against its index
    /// row, returning the verified bytes.
    pub fn verify_entry_bytes(&self, entry: &IndexEntry) -> Result<Vec<u8>, PackError> {
        let expected = encode_entry_header(&entry.hash, entry.len);
        let found = self.read_entry_header(entry)?;
        if found != expected {
            return Err(malformed(format!(
                "entry {} header disagrees with the index",
                hex_from_raw(&entry.hash)
            )));
        }
        let bytes = self.read_entry(entry)?;
        let digest = checkpoint_format::Sha256::digest(&bytes);
        if digest != entry.hash {
            return Err(malformed(format!(
                "entry {} payload hashes to {}",
                hex_from_raw(&entry.hash),
                hex_from_raw(&digest)
            )));
        }
        Ok(bytes)
    }

    /// Verify every entry header and payload hash in the pack, in file-offset
    /// order for sequential streaming reads.
    pub fn verify_body(&self) -> Result<(), PackError> {
        let mut entries: Vec<&IndexEntry> = self.index.entries.iter().collect();
        entries.sort_unstable_by_key(|entry| entry.offset);
        for entry in entries {
            self.verify_entry(entry)?;
        }
        Ok(())
    }
}

/// Where a packed copy lives.
#[derive(Debug, Clone, Copy)]
pub struct Loc {
    pub pack: u32,
    pub entry: IndexEntry,
}

/// Why a pack could not be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnreadablePackCause {
    /// An I/O or metadata error prevented reading the pack.
    Io,
    /// The pack header names a newer format version this build cannot read.
    Unsupported,
    /// The pack's bytes are truncated, corrupt, or fail structural checks.
    Malformed,
    /// The directory entry is not a regular file (for example a directory or symlink).
    NotRegular,
}

/// A pack that is present but could not be loaded.
#[derive(Debug, Clone)]
pub struct UnreadablePack {
    pub file_name: String,
    pub cause: UnreadablePackCause,
    pub reason: String,
}

/// Every loadable pack of a store, plus an in-memory hash map over all of
/// them. Immutable once built.
#[derive(Debug, Default)]
pub struct PackSet {
    packs: Vec<Arc<PackFile>>,
    first: HashKeyed<Loc>,
    extra: HashKeyed<Vec<Loc>>,
    pub unreadable: Vec<UnreadablePack>,
    /// Files in `objects/pack/` that are not `<64 hex>.pack`.
    pub unknown: Vec<String>,
}

impl PackSet {
    pub fn from_parts(
        packs: Vec<Arc<PackFile>>,
        unreadable: Vec<UnreadablePack>,
        unknown: Vec<String>,
    ) -> PackSet {
        let total: usize = packs.iter().map(|p| p.index.entries.len()).sum();
        let mut first: HashKeyed<Loc> = HashKeyed::default();
        first.reserve(total);
        let mut extra: HashKeyed<Vec<Loc>> = HashKeyed::default();
        for (i, pack) in packs.iter().enumerate() {
            for entry in &pack.index.entries {
                let loc = Loc {
                    pack: i as u32,
                    entry: *entry,
                };
                match first.entry(entry.hash) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(loc);
                    }
                    std::collections::hash_map::Entry::Occupied(_) => {
                        extra.entry(entry.hash).or_default().push(loc);
                    }
                }
            }
        }
        PackSet {
            packs,
            first,
            extra,
            unreadable,
            unknown,
        }
    }

    pub fn packs(&self) -> &[Arc<PackFile>] {
        &self.packs
    }

    pub fn pack(&self, loc: &Loc) -> &PackFile {
        &self.packs[loc.pack as usize]
    }

    pub fn pack_names(&self) -> Vec<String> {
        self.packs.iter().map(|p| p.name.clone()).collect()
    }

    /// Number of distinct objects held across all packs.
    pub fn object_count(&self) -> usize {
        self.first.len()
    }

    /// Size of the (first) packed copy, from the index alone.
    pub fn size_of(&self, hash: &RawHash) -> Option<u64> {
        self.first.get(hash).map(|loc| loc.entry.len)
    }

    pub fn contains(&self, hash: &RawHash) -> bool {
        self.first.contains_key(hash)
    }

    /// Every packed copy of `hash`, first-loaded first.
    pub fn locations<'a>(&'a self, hash: &RawHash) -> impl Iterator<Item = Loc> + 'a {
        self.first
            .get(hash)
            .copied()
            .into_iter()
            .chain(self.extra.get(hash).into_iter().flatten().copied())
    }

    /// Whether any pack failed to load: "absent" cannot be answered.
    pub fn has_unreadable(&self) -> bool {
        !self.unreadable.is_empty()
    }
}

/// `<64 lowercase hex>.pack` -> the stem.
pub fn pack_stem(file_name: &str) -> Option<&str> {
    let stem = file_name.strip_suffix(".pack")?;
    raw_from_hex(stem).map(|_| stem)
}

/// `<64 lowercase hex>.replacing-<pid hex>-<16 hex>.pack` -> the `<64 hex>` stem.
///
/// Created inside `objects/pack/` during Windows conditional replacement so an
/// already-verified committed pack never leaves `objects/pack/` and remains
/// readable until the replacement takes the canonical name.
pub fn pack_replacing_stem(file_name: &str) -> Option<&str> {
    let rest = file_name.strip_suffix(".pack")?;
    let (stem, suffix) = rest.split_once(".replacing-")?;
    raw_from_hex(stem)?;
    let (pid, random) = suffix.split_once('-')?;
    let lower_hex = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    (random.len() == 16 && lower_hex(random) && lower_hex(pid) && pid.len() <= 8).then_some(stem)
}

/// Build a complete pack file in memory from `(bytes, written_at_ms)`
/// objects, returning `(file bytes, pack name)`. For fixtures and small
/// rewrites; the batch writer streams instead.
pub fn encode_pack(objects: &[(&[u8], u64)]) -> (Vec<u8>, String) {
    let mut out = encode_header().to_vec();
    let mut entries = Vec::with_capacity(objects.len());
    for (bytes, written_at_ms) in objects {
        let raw = raw_from_hex(&sha256_hex(bytes)).expect("sha256_hex is 64 lowercase hex");
        entries.push(IndexEntry {
            hash: raw,
            offset: out.len() as u64,
            len: bytes.len() as u64,
            written_at_ms: *written_at_ms,
        });
        out.extend_from_slice(&encode_entry_header(&raw, bytes.len() as u64));
        out.extend_from_slice(bytes);
    }
    let tail = encode_tail(&mut entries, out.len() as u64);
    out.extend_from_slice(&tail.bytes);
    (out, tail.name)
}
