//! The stat cache: a NON-AUTHORITATIVE memo of "this path, with exactly this
//! stat tuple, hashed to H", in the spirit of git's index and jj's tree
//! state. It exists to avoid re-reading and re-hashing files that have not
//! changed; it can never be a source of truth.
//!
//! # The law
//!
//! The cache can only ever cause MORE hashing, never a wrong hash:
//!
//! - any parse error, checksum failure, version mismatch, foreign root,
//!   oversize file or unreadable file loads as an EMPTY cache (never a
//!   refusal, never partial trust);
//! - an entry is consulted only for a path whose fresh stat tuple is
//!   field-for-field equal to the stored one (size, mtime, ctime where the
//!   platform has it, birth time where the fs has it, inode and device where
//!   the platform has them, st_mode);
//! - RACY protection (git's racy-index rule, made per entry): an entry is
//!   trusted only if its mtime AND ctime are strictly older than the moment
//!   the file's bytes began to be read, minus a safety margin
//!   ([`DEFAULT_RACY_MARGIN`], 2 s: the coarsest timestamp granularity in
//!   common use is FAT's 2 s). A write landing after that moment gets a
//!   timestamp no older than `read_at - granularity`, so it either changes
//!   the tuple or the entry was never trusted in the first place;
//! - an entry is only ever RECORDED from a read whose before/after handle
//!   stats are identical, so a file that changed while being read is never
//!   cached;
//! - missing fields mean less caching, never different answers: a platform
//!   that cannot observe mtime caches nothing; one without ctime/inode
//!   (Windows through std) trusts a smaller tuple (see the platform limits).
//!
//! # Platform limits, stated honestly
//!
//! On Unix a same-size in-place edit that restores the old mtime (utimes) is
//! still caught because ctime moves and cannot be set from userspace. On
//! Windows, std exposes size, last-write time, creation time and attributes
//! but NOT the change time or the file id (both are nightly-only), so an
//! in-place same-size edit whose last-write time is forged back to its old
//! value is NOT detected there; an ordinary edit (new last-write time) or a
//! replaced file (new creation time) is. Filesystems whose clocks disagree
//! with this machine's by more than the margin (network mounts) while having
//! coarse timestamps weaken the racy rule the same way they weaken git's.
//!
//! Store location, format and bounds: one file per capture root under the
//! store's `cache/` directory, written atomically (temp + rename, no fsync:
//! a torn file fails its trailing SHA-256 and is ignored), versioned, and
//! bounded to [`MAX_CACHE_BYTES`] / [`MAX_CACHE_ENTRIES`].

use std::collections::HashMap;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::Digest;

/// The default racy margin: strictly more than the coarsest timestamp
/// granularity in common use (FAT, 2 s).
pub const DEFAULT_RACY_MARGIN: Duration = Duration::from_secs(2);

/// Hard bound on the cache file read back (a bigger file is ignored).
pub const MAX_CACHE_BYTES: u64 = 96 * 1024 * 1024;

/// Hard bound on stored entries (the walk's own ceiling is 128 Ki entries).
pub const MAX_CACHE_ENTRIES: usize = 262_144;

const MAGIC: &[u8; 8] = b"CPSTATC\0";
const VERSION: u32 = 1;
/// Smallest possible serialized entry: path length + empty path + stamp +
/// read_at + hash. Used to reject absurd counts before allocating.
const MIN_ENTRY_BYTES: usize = 4 + 8 + 16 + 1 + 16 + 16 + 8 + 8 + 4 + 16 + 32;

/// Wall clock as signed nanoseconds since the Unix epoch.
pub fn now_ns() -> i128 {
    system_time_ns(SystemTime::now())
}

fn system_time_ns(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

/// Everything a stat observation says about one regular file. Equality of
/// the whole tuple is the cache's validity test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatStamp {
    pub size: u64,
    pub mtime_ns: i128,
    /// Inode change time: Unix only (unforgeable from userspace).
    pub ctime_ns: Option<i128>,
    /// Birth/creation time where the filesystem reports one.
    pub birth_ns: Option<i128>,
    pub inode: Option<u64>,
    pub device: Option<u64>,
    /// Full `st_mode` (file type and permission bits), Unix only.
    pub mode: Option<u32>,
}

impl StatStamp {
    /// The stamp of an observed file, or `None` when the platform cannot
    /// give a modification time (then nothing is cached).
    pub fn of(meta: &Metadata) -> Option<StatStamp> {
        let mtime_ns = system_time_ns(meta.modified().ok()?);
        let birth_ns = meta.created().ok().map(system_time_ns);
        #[cfg(unix)]
        let (ctime_ns, inode, device, mode) = {
            use std::os::unix::fs::MetadataExt;
            (
                Some(i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())),
                Some(meta.ino()),
                Some(meta.dev()),
                Some(meta.mode()),
            )
        };
        #[cfg(not(unix))]
        let (ctime_ns, inode, device, mode) = (None, None, None, None);
        Some(StatStamp {
            size: meta.len(),
            mtime_ns,
            ctime_ns,
            birth_ns,
            inode,
            device,
            mode,
        })
    }

    /// The newest timestamp in the tuple: what the racy rule compares.
    fn newest_ns(&self) -> i128 {
        self.mtime_ns.max(self.ctime_ns.unwrap_or(i128::MIN))
    }
}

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
            hash: hex_to_bytes(hash_hex)?,
        })
    }
}

/// Where the cache lives and how paranoid it is.
#[derive(Debug, Clone)]
pub struct StatCacheOptions {
    /// The cache file.
    pub path: PathBuf,
    /// The racy margin; see the module docs. Production uses the default;
    /// tests shrink it to exercise the rule without sleeping seconds.
    pub racy_margin: Duration,
}

impl StatCacheOptions {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        StatCacheOptions {
            path: path.into(),
            racy_margin: DEFAULT_RACY_MARGIN,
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
        if let Some(entries) = read_entries(&options.path, root_identity) {
            cache.entries = entries;
        }
        cache
    }

    /// The cached hash (hex) for `rel` iff the stored tuple equals `stamp`
    /// and the entry is not racy.
    pub fn lookup(&self, rel: &str, stamp: &StatStamp) -> Option<String> {
        let entry = self.entries.get(rel)?;
        if entry.stamp != *stamp {
            return None;
        }
        // Racy: the newest timestamp is not strictly older than the read
        // start minus the margin. Such an entry is never trusted.
        if entry.stamp.newest_ns() >= entry.read_at_ns.saturating_sub(self.racy_margin_ns) {
            return None;
        }
        Some(bytes_to_hex(&entry.hash))
    }

    /// Carry a still-valid entry forward unchanged into a new generation.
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

    /// Persist atomically (temp file + rename). Best effort by contract:
    /// callers ignore the error, the cache is only an optimisation.
    pub fn store(&self, options: &StatCacheOptions, root_identity: &str) -> std::io::Result<()> {
        use std::io::Write;
        let bytes = self.serialize(root_identity);
        let dir = options
            .path
            .parent()
            .ok_or_else(|| std::io::Error::other("cache path has no parent"))?;
        match std::fs::symlink_metadata(dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(std::io::Error::other("cache dir is not a directory")),
            Err(_) => std::fs::create_dir_all(dir)?,
        }
        let tmp = dir.join(format!(
            ".stat-{}-{}.tmp",
            std::process::id(),
            now_ns().unsigned_abs()
        ));
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            drop(file);
            std::fs::rename(&tmp, &options.path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn serialize(&self, root_identity: &str) -> Vec<u8> {
        let mut rows: Vec<(&String, &Entry)> = self.entries.iter().collect();
        rows.sort_by(|a, b| a.0.cmp(b.0));
        rows.truncate(MAX_CACHE_ENTRIES);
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
            out.extend_from_slice(&s.mtime_ns.to_le_bytes());
            let flags = u8::from(s.ctime_ns.is_some())
                | u8::from(s.birth_ns.is_some()) << 1
                | u8::from(s.inode.is_some()) << 2
                | u8::from(s.device.is_some()) << 3
                | u8::from(s.mode.is_some()) << 4;
            out.push(flags);
            out.extend_from_slice(&s.ctime_ns.unwrap_or(0).to_le_bytes());
            out.extend_from_slice(&s.birth_ns.unwrap_or(0).to_le_bytes());
            out.extend_from_slice(&s.inode.unwrap_or(0).to_le_bytes());
            out.extend_from_slice(&s.device.unwrap_or(0).to_le_bytes());
            out.extend_from_slice(&s.mode.unwrap_or(0).to_le_bytes());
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
    std::fs::File::open(path)
        .ok()?
        .take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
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
        if flags & !0b1_1111 != 0 {
            return None;
        }
        let ctime = c.i128()?;
        let birth = c.i128()?;
        let inode = c.u64()?;
        let device = c.u64()?;
        let mode = c.u32()?;
        let read_at_ns = c.i128()?;
        let hash: [u8; 32] = c.take(32)?.try_into().ok()?;
        entries.insert(
            rel,
            Entry {
                stamp: StatStamp {
                    size,
                    mtime_ns,
                    ctime_ns: (flags & 1 != 0).then_some(ctime),
                    birth_ns: (flags & 2 != 0).then_some(birth),
                    inode: (flags & 4 != 0).then_some(inode),
                    device: (flags & 8 != 0).then_some(device),
                    mode: (flags & 16 != 0).then_some(mode),
                },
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
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// A bounded default worker count: hashing is CPU+IO, more than a handful
/// of threads only fights the page cache.
pub fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
}

/// Run `work` over `items` on up to `threads` OS threads and return the
/// results IN ITEM ORDER, whatever order they finished in.
pub fn run_ordered<T, R, F>(items: &[T], threads: usize, work: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(usize, &T) -> R + Sync,
{
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    let threads = threads.clamp(1, items.len().max(1));
    if threads == 1 {
        return items.iter().enumerate().map(|(i, t)| work(i, t)).collect();
    }
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                let result = work(i, item);
                *slots[i].lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(|p| p.into_inner())
                .expect("every slot is filled before the scope ends")
        })
        .collect()
}

/// The stat tuple of the regular file at `root_path`/`rel`, by ONE
/// path-based lstat (no handle, no per-component opens: the rooted
/// authority's walk costs a dozen syscalls per file, which would eat the
/// whole point of the cache). This is a PROBE: its answer is only ever
/// compared for equality against a stored tuple that includes device and
/// inode, so a path trick (swapped directory, symlinked component) can at
/// worst point it at a different inode, which then fails the comparison, or
/// at the very same inode, whose content is by definition the cached one.
/// Every byte actually READ still goes through the rooted authority.
pub fn probe_stamp(root_path: &Path, rel: &str) -> Option<StatStamp> {
    let mut path = root_path.to_path_buf();
    path.extend(rel.split('/'));
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_file().then(|| StatStamp::of(&meta)).flatten()
}

/// The per-path result of [`hash_files_cached`].
pub type HashOutcome = Result<Option<String>, checkpoint_format::CheckpointError>;

/// Hash many files for OBSERVATION (diff): stream under `budget`, nothing
/// retained. Each file is first probed against the cache (open + fstat, a
/// tuple match skips the read); misses stream through the rooted authority's
/// own `hash_file_streaming` (so errors and budgets are unchanged) on a
/// bounded pool of threads. Results come back in `paths` order. A new cache
/// generation is persisted best-effort.
///
/// A row is recorded only when the stat tuple observed on a handle opened
/// BEFORE the read equals the tuple on a handle opened AFTER it, and the
/// number of bytes hashed equals the size in that tuple.
pub fn hash_files_cached<D>(
    root_path: &Path,
    root: &checkpoint_fs::RootedDir<D>,
    paths: &[String],
    budget: checkpoint_fs::ByteBudget,
    root_identity: &str,
    options: Option<&StatCacheOptions>,
) -> Vec<HashOutcome>
where
    D: checkpoint_fs::backend::DirHandle + Sync,
{
    let old = match options {
        Some(options) => StatCache::load(options, root_identity),
        None => StatCache::empty(DEFAULT_RACY_MARGIN),
    };
    let caching = options.is_some();
    let stamp_of = |rel: &str| probe_stamp(root_path, rel);
    enum Learn {
        Carried,
        New(Learned),
        Nothing,
    }
    let rows: Vec<(HashOutcome, Learn)> =
        run_ordered(paths, default_threads(), |_, rel: &String| {
            if !caching {
                return (
                    root.hash_file_streaming(rel, budget)
                        .map(|found| found.map(|(_, hex)| hex)),
                    Learn::Nothing,
                );
            }
            let read_at = now_ns();
            let before = stamp_of(rel);
            if let Some(stamp) = &before {
                if let Some(hex) = old.lookup(rel, stamp) {
                    return (Ok(Some(hex)), Learn::Carried);
                }
            }
            match root.hash_file_streaming(rel, budget) {
                Ok(Some((outcome, hex))) => {
                    let learned = before
                        .filter(|b| b.size == outcome.bytes && stamp_of(rel).as_ref() == Some(b))
                        .and_then(|b| Learned::new(b, read_at, &hex))
                        .map_or(Learn::Nothing, Learn::New);
                    (Ok(Some(hex)), learned)
                }
                Ok(None) => (Ok(None), Learn::Nothing),
                Err(error) => (Err(error), Learn::Nothing),
            }
        });
    let mut out = Vec::with_capacity(rows.len());
    if caching {
        let mut next = StatCache::empty(old.racy_margin());
        let mut dirty = false;
        for (rel, (outcome, learn)) in paths.iter().zip(rows) {
            match learn {
                Learn::Carried => old.carry(rel, &mut next),
                Learn::New(learned) => {
                    next.learn(rel, learned);
                    dirty = true;
                }
                Learn::Nothing => {}
            }
            out.push(outcome);
        }
        if let Some(options) = options {
            if dirty || next.len() != old.len() {
                let _ = next.store(options, root_identity);
            }
        }
    } else {
        out.extend(rows.into_iter().map(|(outcome, _)| outcome));
    }
    out
}
