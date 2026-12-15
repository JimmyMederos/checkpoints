//! Historical cache rows, the bounded binary codec and atomic persistence.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::Digest;

use super::stamp::{StatStamp, HAS_ALL, HAS_BIRTH, HAS_CTIME, HAS_DEVICE, HAS_INODE, HAS_MODE};

/// The historical candidate filter's default timestamp margin (FAT: 2 s).
/// A margin cannot make a metadata match prove content equality.
pub const DEFAULT_RACY_MARGIN: Duration = Duration::from_secs(2);

/// Hard bound on the cache file read back (a bigger file is ignored).
pub const MAX_CACHE_BYTES: u64 = 1024 * 1024 * 1024;

/// Hard bound on stored entries: the walk's own ceiling (4 Mi entries), so a
/// tree the walk accepts can be cached whole.
pub const MAX_CACHE_ENTRIES: usize = 4 * 1024 * 1024;

const MAGIC: &[u8; 8] = b"CPSTATC\0";
const VERSION: u32 = 1;
/// Smallest possible serialized entry: path length + empty path + stamp +
/// read_at + hash. Used to reject absurd counts before allocating.
const MIN_ENTRY_BYTES: usize = 4 + 8 + 16 + 1 + 16 + 16 + 8 + 8 + 4 + 16 + 32;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    stamp: StatStamp,
    /// Wall clock when the hashing read of this file began.
    read_at_ns: i128,
    hash: [u8; 32],
}

/// A freshly learned cache row: what a capture/diff read hands back so the
/// cache can be rebuilt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Learned {
    stamp: StatStamp,
    read_at_ns: i128,
    hash: [u8; 32],
}

impl Learned {
    /// Build from a stamp observed identically before and after a read of
    /// the file, the instant the read began, and the hex digest it produced.
    /// `None` when the digest is not a valid sha256 hex string.
    pub fn new(stamp: StatStamp, read_at_ns: i128, hash_hex: &str) -> Option<Learned> {
        Some(Learned {
            stamp,
            read_at_ns,
            hash: super::hex_to_bytes(hash_hex)?,
        })
    }
}

/// Where the historical table lives and its candidate timestamp filter.
#[derive(Debug, Clone)]
pub struct StatCacheOptions {
    /// The cache file.
    pub path: PathBuf,
    /// The racy margin; see the module docs. Production uses the default;
    /// tests shrink it to exercise the rule without sleeping seconds.
    pub racy_margin: Duration,
    /// The store the cache lives in, as an authority the caller already
    /// holds, and the cache file's name under it. When set, the table is
    /// read and written through this handle and `path` is only a label:
    /// nothing re-resolves the store's path.
    store: Option<StoreCache>,
}

/// A held store authority and the cache file's store-relative name.
#[derive(Clone)]
struct StoreCache {
    store: std::sync::Arc<checkpoint_fs::PlatformRootedDir>,
    rel: String,
}

impl std::fmt::Debug for StoreCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreCache")
            .field("rel", &self.rel)
            .finish()
    }
}

/// The read budget for one cache file.
const CACHE_BUDGET: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget {
    role: "stat-cache",
    bytes: MAX_CACHE_BYTES,
};

impl StatCacheOptions {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        StatCacheOptions {
            path: path.into(),
            racy_margin: DEFAULT_RACY_MARGIN,
            store: None,
        }
    }

    /// The conventional cache for a capture root ([`cache_file_for`]),
    /// read and written through `store`, an authority on the store the
    /// caller already holds (`store_root` is its path, for the label).
    pub fn in_store(
        store: std::sync::Arc<checkpoint_fs::PlatformRootedDir>,
        store_root: &Path,
        root_identity: &str,
    ) -> Self {
        StatCacheOptions {
            path: cache_file_for(store_root, root_identity),
            racy_margin: DEFAULT_RACY_MARGIN,
            store: Some(StoreCache {
                store,
                rel: format!("cache/stat-{root_identity}.bin"),
            }),
        }
    }

    pub fn with_racy_margin(mut self, margin: Duration) -> Self {
        self.racy_margin = margin;
        self
    }
}

/// The conventional cache file for a capture root inside a store root:
/// `<store>/cache/stat-<root identity>.bin`.
pub fn cache_file_for(store_root: &Path, root_identity: &str) -> PathBuf {
    store_root
        .join("cache")
        .join(format!("stat-{root_identity}.bin"))
}

/// The in-memory cache. Cheap to look up from many threads (`&self`).
#[derive(Debug, Default)]
pub struct StatCache {
    entries: HashMap<String, Entry>,
    racy_margin_ns: i128,
}

impl StatCache {
    pub fn empty(racy_margin: Duration) -> Self {
        StatCache {
            entries: HashMap::new(),
            racy_margin_ns: racy_margin.as_nanos() as i128,
        }
    }

    pub fn racy_margin(&self) -> Duration {
        Duration::from_nanos(self.racy_margin_ns.max(0) as u64)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Load `options.path` for `root_identity`. EVERY failure — missing,
    /// unreadable, oversize, truncated, corrupt, wrong version, foreign
    /// root — yields an empty cache.
    pub fn load(options: &StatCacheOptions, root_identity: &str) -> StatCache {
        let mut cache = StatCache::empty(options.racy_margin);
        let entries = match &options.store {
            Some(held) => held
                .store
                .read_file_bounded(&held.rel, CACHE_BUDGET)
                .ok()
                .flatten()
                .and_then(|bytes| parse_entries(&bytes, root_identity)),
            None => read_entries(&options.path, root_identity),
        };
        if let Some(entries) = entries {
            cache.entries = entries;
        }
        cache
    }

    /// A HISTORICAL candidate hash (hex) for `rel` iff the stored tuple
    /// equals `stamp` and the entry passes the timestamp-margin heuristic.
    /// Even a matching, old tuple can name different current bytes: callers
    /// must read and hash the content before accepting a digest. Capture
    /// and observation never use this method to skip reads.
    pub fn lookup(&self, rel: &str, stamp: &StatStamp) -> Option<String> {
        let entry = self.entries.get(rel)?;
        if entry.stamp != *stamp {
            return None;
        }
        // Racy: the newest timestamp is not strictly older than the read
        // start minus the margin. Do not offer such an entry as a candidate.
        if entry.stamp.newest_ns() >= entry.read_at_ns.saturating_sub(self.racy_margin_ns) {
            return None;
        }
        Some(bytes_to_hex(&entry.hash))
    }

    /// Carry a historical entry forward unchanged into a new generation.
    /// This does not establish its agreement with current source bytes.
    pub fn carry(&self, rel: &str, into: &mut StatCache) {
        if let Some(entry) = self.entries.get(rel) {
            into.entries.insert(rel.to_string(), entry.clone());
        }
    }

    pub fn learn(&mut self, rel: &str, learned: Learned) {
        self.entries.insert(
            rel.to_string(),
            Entry {
                stamp: learned.stamp,
                read_at_ns: learned.read_at_ns,
                hash: learned.hash,
            },
        );
    }

    /// Record a row verified by a fresh content read. Preserve an identical
    /// historical row (including its read time) to avoid cache-file writes.
    /// Returns whether the recorded row differs from the previous table.
    pub(crate) fn remember_verified(
        &mut self,
        rel: &str,
        learned: Learned,
        previous: Option<&StatCache>,
    ) -> bool {
        if let Some(previous) = previous {
            if previous
                .entries
                .get(rel)
                .is_some_and(|entry| entry.stamp == learned.stamp && entry.hash == learned.hash)
            {
                previous.carry(rel, self);
                return false;
            }
        }
        self.learn(rel, learned);
        true
    }

    /// Persist atomically (a staging file beside it, renamed over it).
    /// Best effort by contract: callers ignore the error, the cache is only
    /// an optimisation. The write goes through a rooted authority on the
    /// cache file's grandparent (the store): `cache/` is created and walked
    /// without following a link, and nothing is resolved by path below it.
    pub fn store(&self, options: &StatCacheOptions, root_identity: &str) -> std::io::Result<()> {
        let bytes = self.serialize(root_identity);
        if let Some(held) = &options.store {
            return held
                .store
                .durable_write(
                    &held.rel,
                    &bytes,
                    checkpoint_fs::PublishOptions::ATOMIC_ONLY,
                )
                .map(|_| ())
                .map_err(|e| std::io::Error::other(e.to_string()));
        }
        let (base, rel) = rooted_location(&options.path)?;
        // As before the held-store form existed: a path-named cache creates
        // the directories above its own (a fresh `new/store/cache/stat.bin`).
        if std::fs::symlink_metadata(base).is_err() {
            std::fs::create_dir_all(base)?;
        }
        let root = checkpoint_fs::PlatformRootedDir::open(base)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        root.durable_write(&rel, &bytes, checkpoint_fs::PublishOptions::ATOMIC_ONLY)
            .map(|_| ())
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    fn serialize(&self, root_identity: &str) -> Vec<u8> {
        let mut rows: Vec<(&String, &Entry)> = self.entries.iter().collect();
        rows.sort_by(|a, b| a.0.cmp(b.0));
        rows.truncate(MAX_CACHE_ENTRIES);
        // Never write a file the loader would refuse for size: keep the
        // rows that fit under the byte bound (the rest are simply re-hashed).
        let mut budget = MAX_CACHE_BYTES.saturating_sub(1024 + root_identity.len() as u64);
        let fitting = rows
            .iter()
            .take_while(|(path, _)| {
                let row = (MIN_ENTRY_BYTES + path.len()) as u64;
                budget = budget.saturating_sub(row);
                budget > 0
            })
            .count();
        rows.truncate(fitting);
        let mut out = Vec::with_capacity(64 + rows.len() * 140);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(root_identity.len() as u16).to_le_bytes());
        out.extend_from_slice(root_identity.as_bytes());
        out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for (path, entry) in rows {
            let s = &entry.stamp;
            out.extend_from_slice(&(path.len() as u32).to_le_bytes());
            out.extend_from_slice(path.as_bytes());
            out.extend_from_slice(&s.size.to_le_bytes());
            out.extend_from_slice(&i128::from(s.mtime_ns).to_le_bytes());
            // The on-disk flag byte is the in-memory one: bit 0 ctime, 1
            // birth, 2 inode, 3 device, 4 mode (format version 1 unchanged).
            out.push(s.present);
            out.extend_from_slice(&i128::from(s.ctime_ns).to_le_bytes());
            out.extend_from_slice(&i128::from(s.birth_ns).to_le_bytes());
            out.extend_from_slice(&s.inode.to_le_bytes());
            out.extend_from_slice(&s.device.to_le_bytes());
            out.extend_from_slice(&s.mode.to_le_bytes());
            out.extend_from_slice(&entry.read_at_ns.to_le_bytes());
            out.extend_from_slice(&entry.hash);
        }
        let digest = sha2::Sha256::digest(&out);
        out.extend_from_slice(&digest);
        out
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let slice = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i128(&mut self) -> Option<i128> {
        Some(i128::from_le_bytes(self.take(16)?.try_into().ok()?))
    }
}

fn read_entries(path: &Path, root_identity: &str) -> Option<HashMap<String, Entry>> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_CACHE_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    checkpoint_fs::wait_limit::bounded(|| std::fs::File::open(path))
        .ok()?
        .take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    parse_entries(&bytes, root_identity)
}

/// Decode a cache file's bytes; `None` for anything not a valid table for
/// `root_identity` (the cache is only an optimisation).
fn parse_entries(bytes: &[u8], root_identity: &str) -> Option<HashMap<String, Entry>> {
    if bytes.len() as u64 > MAX_CACHE_BYTES || bytes.len() < MAGIC.len() + 32 {
        return None;
    }
    let (body, tail) = bytes.split_at(bytes.len() - 32);
    if sha2::Sha256::digest(body).as_slice() != tail {
        return None;
    }
    let mut c = Cursor { bytes: body, at: 0 };
    if c.take(MAGIC.len())? != MAGIC || c.u32()? != VERSION {
        return None;
    }
    let id_len = c.u16()? as usize;
    if c.take(id_len)? != root_identity.as_bytes() {
        return None;
    }
    let count = c.u32()? as usize;
    if count > MAX_CACHE_ENTRIES || count > (body.len() - c.at) / MIN_ENTRY_BYTES {
        return None;
    }
    let mut entries = HashMap::with_capacity(count);
    for _ in 0..count {
        let path_len = c.u32()? as usize;
        let rel = std::str::from_utf8(c.take(path_len)?).ok()?.to_string();
        let size = c.u64()?;
        let mtime_ns = c.i128()?;
        let flags = c.u8()?;
        if flags & !HAS_ALL != 0 {
            return None;
        }
        let ctime = c.i128()?;
        let birth = c.i128()?;
        let inode = c.u64()?;
        let device = c.u64()?;
        let mode = c.u32()?;
        let read_at_ns = c.i128()?;
        let hash: [u8; 32] = c.take(32)?.try_into().ok()?;
        // A stored time outside the compact range was never trusted anyway:
        // the row is dropped (more hashing, never a wrong hit).
        let Some(stamp) = StatStamp::assemble(
            size,
            mtime_ns,
            (flags & HAS_CTIME != 0).then_some(ctime),
            (flags & HAS_BIRTH != 0).then_some(birth),
            (flags & HAS_INODE != 0).then_some(inode),
            (flags & HAS_DEVICE != 0).then_some(device),
            (flags & HAS_MODE != 0).then_some(mode),
        ) else {
            continue;
        };
        entries.insert(
            rel,
            Entry {
                stamp,
                read_at_ns,
                hash,
            },
        );
    }
    (c.at == body.len()).then_some(entries)
}

pub(crate) fn hex_to_bytes(hex: &str) -> Option<[u8; 32]> {
    let raw = hex.as_bytes();
    if raw.len() != 64 {
        return None;
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, pair) in raw.chunks(2).enumerate() {
        out[i] = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    Some(out)
}

fn bytes_to_hex(bytes: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 15)] as char);
    }
    out
}

/// Where [`StatCache::store`] writes `path`: a base directory to open and a
/// relative name under it (`cache/stat-....bin` under the store).
fn rooted_location(path: &Path) -> std::io::Result<(&Path, String)> {
    let text = |name: Option<&std::ffi::OsStr>| -> std::io::Result<String> {
        name.and_then(|n| n.to_str())
            .map(str::to_string)
            .ok_or_else(|| std::io::Error::other("the cache path has no usable file name"))
    };
    let name = text(path.file_name())?;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| std::io::Error::other("cache path has no parent"))?;
    // A relative `cache/stat.bin` names `cache` under the working
    // directory, which may not exist yet: `durable_write` creates it.
    let Some(dir_name) = dir.file_name() else {
        // `/stat.bin`: the root itself holds the file.
        return Ok((dir, name));
    };
    let base = dir
        .parent()
        .filter(|b| !b.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok((base, format!("{}/{name}", text(Some(dir_name))?)))
}

#[cfg(test)]
mod tests {
    use super::rooted_location;
    use std::path::Path;

    #[test]
    fn the_cache_file_is_written_under_its_grandparent() {
        let (base, rel) = rooted_location(Path::new("/s/store/cache/stat-x.bin")).unwrap();
        assert_eq!(base, Path::new("/s/store"));
        assert_eq!(rel, "cache/stat-x.bin");
        let (base, rel) = rooted_location(Path::new("cache/stat-x.bin")).unwrap();
        assert_eq!(base, Path::new("."));
        assert_eq!(rel, "cache/stat-x.bin");
    }
}
