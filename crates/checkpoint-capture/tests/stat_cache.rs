//! Adversarial tests for the stat cache and the parallel capture path.
//!
//! The law under test: every selected file is read and hashed; historical
//! metadata never supplies a current digest. Cache-enabled and cache-less
//! captures of the same tree must produce identical manifests.

#![cfg(target_os = "linux")]

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use checkpoint_capture::stat_cache::MAX_CACHE_BYTES;
use checkpoint_capture::{
    capture_files, capture_files_cached, hash_files_cached, hash_files_cached_stamped,
    CaptureRequest, CaptureSink, MemorySink, RaceProbe, StatCache, StatCacheOptions, StatStamp,
};
use checkpoint_format::{CheckpointError, JsonValue};
use checkpoint_fs::{ByteBudget, StdRootedDir};
use sha2::Digest;

// ------------------------------------------------------------------ helpers

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-statcache-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        TempDir(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// A sink that counts submitted blobs, not physical store writes. Reads
/// are counted independently by RaceProbe.
#[derive(Default)]
struct CountingSink {
    inner: MemorySink,
    submissions: usize,
}

impl CaptureSink for CountingSink {
    fn blob(&mut self, bytes: &[u8]) -> Result<String, CheckpointError> {
        self.submissions += 1;
        self.inner.blob(bytes)
    }
    fn has_blob(&mut self, hash: &str, size: u64) -> bool {
        self.inner.has_blob(hash, size)
    }
}

#[derive(Default)]
struct CountReads(AtomicUsize);

impl RaceProbe for CountReads {
    fn on_hashed(&self, _rel: &str) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

const MARGIN: Duration = Duration::from_millis(50);

/// Let every timestamp written so far fall outside the (shrunken) racy
/// margin, the way real files age.
fn settle() {
    std::thread::sleep(MARGIN + Duration::from_millis(30));
}

fn options(dir: &Path) -> StatCacheOptions {
    StatCacheOptions::new(dir.join("cache").join("stat-test.bin")).with_racy_margin(MARGIN)
}

fn request() -> CaptureRequest {
    CaptureRequest {
        root_id: Some("test-root".to_string()),
        captured_at: Some("2026-01-01T00:00:00.000Z".to_string()),
        ..CaptureRequest::default()
    }
}

fn capture(root: &Path, sink: &mut CountingSink, cache: Option<&StatCacheOptions>) -> JsonValue {
    let rooted = StdRootedDir::open(root).unwrap();
    capture_files_cached(root, &rooted, request(), sink, &(), cache)
        .unwrap()
        .payload
}

/// The reference: no cache, fresh sink.
fn reference(root: &Path) -> JsonValue {
    let rooted = StdRootedDir::open(root).unwrap();
    capture_files(root, &rooted, request(), &mut MemorySink::default(), &())
        .unwrap()
        .payload
}

fn set_mtime(path: &Path, when: SystemTime) {
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

fn mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn hash_of<'a>(payload: &'a JsonValue, path: &str) -> &'a str {
    let entries = payload.as_object().unwrap().get("entries").unwrap();
    for entry in entries.as_array().unwrap() {
        let entry = entry.as_object().unwrap();
        if entry.get("path").unwrap().as_str() == Some(path) {
            return entry.get("hash").unwrap().as_str().unwrap();
        }
    }
    panic!("no entry for {path}");
}

fn tree(root: &Path, files: usize) {
    for i in 0..files {
        let dir = root.join(format!("d{}", i % 4));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("f{i}.txt")),
            format!("content of file {i}\n"),
        )
        .unwrap();
    }
}

fn old() -> SystemTime {
    SystemTime::now() - Duration::from_secs(3600)
}

// -------------------------------------------------------------------- hits

#[test]
fn unchanged_tree_is_reread_and_submitted_without_rewriting_the_cache() {
    let base = TempDir::new("hit");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 24);
    let opts = options(base.path());
    settle();

    let mut sink = CountingSink::default();
    let first = capture(&root, &mut sink, Some(&opts));
    assert_eq!(sink.submissions, 24);
    assert!(opts.path.exists(), "the cache is written after a capture");
    let written = std::fs::metadata(&opts.path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));

    let rooted = StdRootedDir::open(&root).unwrap();
    let reads = CountReads::default();
    let second = capture_files_cached(&root, &rooted, request(), &mut sink, &reads, Some(&opts))
        .unwrap()
        .payload;
    assert_eq!(
        reads.0.load(Ordering::SeqCst),
        24,
        "every file was hashed again"
    );
    assert_eq!(
        sink.submissions, 48,
        "every fresh file goes through the sink"
    );
    assert_eq!(
        std::fs::metadata(&opts.path).unwrap().modified().unwrap(),
        written,
        "identical verified rows do not rewrite the cache"
    );
    assert_eq!(first, second);
    assert_eq!(second, reference(&root));
}

/// A cache named by a path whose directories do not exist yet creates them,
/// as it always did.
#[test]
fn a_path_named_cache_creates_its_missing_directories() {
    let base = TempDir::new("fresh-dirs");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 3);
    let opts = StatCacheOptions::new(base.path().join("new/store/cache/stat.bin"))
        .with_racy_margin(MARGIN);
    settle();
    let mut sink = CountingSink::default();
    capture(&root, &mut sink, Some(&opts));
    assert!(opts.path.exists(), "the cache was not written");
}

#[test]
fn a_cached_hash_is_useless_without_its_blob() {
    let base = TempDir::new("noblob");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 6);
    let opts = options(base.path());
    settle();
    let mut sink = CountingSink::default();
    capture(&root, &mut sink, Some(&opts));
    // A different (empty) store: the cache must not vouch for blobs it
    // cannot see there.
    let mut fresh = CountingSink::default();
    let payload = capture(&root, &mut fresh, Some(&opts));
    assert_eq!(fresh.submissions, 6);
    assert_eq!(fresh.inner.blobs.len(), 6);
    assert_eq!(payload, reference(&root));
}

// ------------------------------------------------------------------- racy

#[test]
fn fresh_files_inside_the_racy_window_are_always_rehashed() {
    let base = TempDir::new("racy");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 5);
    // Default 2 s margin and NO settling: every file is brand new.
    let opts = StatCacheOptions::new(base.path().join("cache").join("racy.bin"));
    let mut sink = CountingSink::default();
    capture(&root, &mut sink, Some(&opts));
    assert_eq!(sink.submissions, 5);

    // Same-size edit inside the window, mtime forged back to the exact old
    // value: current content must decide the digest.
    let victim = root.join("d0").join("f0.txt");
    let before = mtime(&victim);
    std::fs::write(&victim, "CONTENT of file 0\n").unwrap();
    set_mtime(&victim, before);

    let payload = capture(&root, &mut sink, Some(&opts));
    assert_eq!(
        hash_of(&payload, "d0/f0.txt"),
        sha256_hex(b"CONTENT of file 0\n")
    );
    assert_eq!(
        sink.submissions, 10,
        "every file was submitted to the sink again"
    );
    assert_eq!(payload, reference(&root));
}

#[test]
fn same_size_edit_with_mtime_forced_back_is_caught_by_content() {
    let base = TempDir::new("ctime");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 4);
    let victim = root.join("d0").join("f0.txt");
    set_mtime(&victim, old());
    let opts = options(base.path());
    settle();
    let mut sink = CountingSink::default();
    capture(&root, &mut sink, Some(&opts));
    capture(&root, &mut sink, Some(&opts));
    assert_eq!(
        sink.submissions, 8,
        "every file was submitted to the sink again"
    );

    let forged = mtime(&victim);
    std::fs::write(&victim, "CONTENT of file 0\n").unwrap();
    set_mtime(&victim, forged);
    assert_eq!(mtime(&victim), forged);

    let payload = capture(&root, &mut sink, Some(&opts));
    assert_eq!(
        sink.submissions, 12,
        "every file was submitted to the sink again"
    );
    assert_eq!(
        hash_of(&payload, "d0/f0.txt"),
        sha256_hex(b"CONTENT of file 0\n")
    );
    assert_eq!(payload, reference(&root));
}

#[test]
fn replacement_by_rename_with_identical_size_and_mtime_is_caught() {
    let base = TempDir::new("rename");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 4);
    let victim = root.join("d1").join("f1.txt");
    set_mtime(&victim, old());
    let opts = options(base.path());
    settle();
    let mut sink = CountingSink::default();
    capture(&root, &mut sink, Some(&opts));

    let forged = mtime(&victim);
    let replacement = root.join("d1").join("incoming");
    std::fs::write(&replacement, "CONTENT of file 1\n").unwrap();
    set_mtime(&replacement, forged);
    std::fs::rename(&replacement, &victim).unwrap();

    let payload = capture(&root, &mut sink, Some(&opts));
    assert_eq!(
        hash_of(&payload, "d1/f1.txt"),
        sha256_hex(b"CONTENT of file 1\n")
    );
    assert_eq!(payload, reference(&root));
}

#[test]
fn mode_only_change_is_recorded_from_the_walk_not_the_cache() {
    use std::os::unix::fs::PermissionsExt;
    let base = TempDir::new("mode");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 3);
    let victim = root.join("d0").join("f0.txt");
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    set_mtime(&victim, old());
    let opts = options(base.path());
    settle();
    let mut sink = CountingSink::default();
    let first = capture(&root, &mut sink, Some(&opts));
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
    settle();
    let second = capture(&root, &mut sink, Some(&opts));
    assert_ne!(first, second, "the new mode must be in the manifest");
    assert_eq!(second, reference(&root));
}

#[test]
fn kind_changes_file_symlink_file_follow_the_tree() {
    let base = TempDir::new("kind");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 3);
    let victim = root.join("d0").join("f0.txt");
    set_mtime(&victim, old());
    let opts = options(base.path());
    settle();
    let mut sink = CountingSink::default();
    capture(&root, &mut sink, Some(&opts));

    std::fs::remove_file(&victim).unwrap();
    std::os::unix::fs::symlink("f3.txt", &victim).unwrap();
    settle();
    assert_eq!(
        capture(&root, &mut sink, Some(&opts)),
        reference(&root),
        "file became a link"
    );

    std::fs::remove_file(&victim).unwrap();
    std::fs::write(&victim, "content of file 0\n").unwrap();
    settle();
    assert_eq!(
        capture(&root, &mut sink, Some(&opts)),
        reference(&root),
        "link became a file again"
    );
}

// ------------------------------------------------------------ bad caches

fn valid_cache_bytes(base: &Path, root: &Path) -> (StatCacheOptions, Vec<u8>) {
    let opts = options(base);
    let mut sink = CountingSink::default();
    settle();
    capture(root, &mut sink, Some(&opts));
    let bytes = std::fs::read(&opts.path).unwrap();
    (opts, bytes)
}

fn identity(root: &Path) -> String {
    checkpoint_capture::payload::root_identity(root)
}

#[test]
fn corrupt_truncated_and_foreign_caches_load_empty() {
    let base = TempDir::new("corrupt");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 5);
    let (opts, good) = valid_cache_bytes(base.path(), &root);
    let id = identity(&root);
    assert!(!StatCache::load(&opts, &id).is_empty(), "the control loads");

    // Every truncation.
    for len in 0..good.len() {
        std::fs::write(&opts.path, &good[..len]).unwrap();
        assert!(StatCache::load(&opts, &id).is_empty(), "truncated to {len}");
    }
    // Every single-byte corruption.
    for at in 0..good.len() {
        let mut bad = good.clone();
        bad[at] ^= 0x40;
        std::fs::write(&opts.path, &bad).unwrap();
        assert!(StatCache::load(&opts, &id).is_empty(), "flipped byte {at}");
    }
    // Foreign VERSION with a perfectly valid checksum.
    let mut foreign = good[..good.len() - 32].to_vec();
    foreign[8..12].copy_from_slice(&999u32.to_le_bytes());
    let digest = sha2::Sha256::digest(&foreign);
    foreign.extend_from_slice(&digest);
    std::fs::write(&opts.path, &foreign).unwrap();
    assert!(StatCache::load(&opts, &id).is_empty(), "foreign version");
    // Foreign ROOT.
    std::fs::write(&opts.path, &good).unwrap();
    assert!(StatCache::load(&opts, "someone-else").is_empty());
    // Garbage, empty, a directory in the way, a symlink in the way.
    std::fs::write(&opts.path, b"not a cache at all").unwrap();
    assert!(StatCache::load(&opts, &id).is_empty());
    std::fs::write(&opts.path, b"").unwrap();
    assert!(StatCache::load(&opts, &id).is_empty());
    std::fs::remove_file(&opts.path).unwrap();
    std::fs::create_dir(&opts.path).unwrap();
    assert!(StatCache::load(&opts, &id).is_empty());
    std::fs::remove_dir(&opts.path).unwrap();
    std::fs::write(base.path().join("real.bin"), &good).unwrap();
    std::os::unix::fs::symlink(base.path().join("real.bin"), &opts.path).unwrap();
    assert!(StatCache::load(&opts, &id).is_empty(), "symlinked cache");
    std::fs::remove_file(&opts.path).unwrap();
    // Over the size bound (sparse).
    let big = std::fs::File::create(&opts.path).unwrap();
    big.set_len(MAX_CACHE_BYTES + 1).unwrap();
    drop(big);
    assert!(StatCache::load(&opts, &id).is_empty(), "oversize");
}

#[test]
fn capture_with_a_poisoned_cache_still_matches_the_reference() {
    let base = TempDir::new("poison");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 8);
    let (opts, good) = valid_cache_bytes(base.path(), &root);
    let want = reference(&root);
    for variant in 0..4 {
        let bytes = match variant {
            0 => good[..good.len() / 2].to_vec(),
            1 => b"garbage".to_vec(),
            2 => {
                let mut b = good.clone();
                let mid = b.len() / 2;
                b[mid] ^= 0xff;
                b
            }
            _ => Vec::new(),
        };
        std::fs::write(&opts.path, bytes).unwrap();
        let mut sink = CountingSink::default();
        let payload = capture(&root, &mut sink, Some(&opts));
        assert_eq!(payload, want, "variant {variant}");
        assert_eq!(sink.submissions, 8, "the fresh sink needs every blob");
        // ...and the capture healed it.
        assert!(!StatCache::load(&opts, &identity(&root)).is_empty());
    }
}

#[test]
fn an_unwritable_cache_location_never_fails_the_capture() {
    let base = TempDir::new("unwritable");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 3);
    // The parent of the cache file is a regular file.
    std::fs::write(base.path().join("cache"), b"in the way").unwrap();
    let opts = options(base.path());
    let mut sink = CountingSink::default();
    assert_eq!(capture(&root, &mut sink, Some(&opts)), reference(&root));
}

// -------------------------------------------------------------- property

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn cache_never_changes_the_manifest_over_random_edits() {
    use std::os::unix::fs::PermissionsExt;
    for seed in 1..=3u64 {
        let base = TempDir::new("prop");
        let root = base.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let mut rng = Lcg(seed * 7919);
        tree(&root, 30);
        let opts = options(base.path());
        let mut store = CountingSink::default();
        let files = |root: &Path| -> Vec<PathBuf> {
            let mut out = Vec::new();
            for d in 0..4 {
                if let Ok(rd) = std::fs::read_dir(root.join(format!("d{d}"))) {
                    out.extend(rd.map(|e| e.unwrap().path()));
                }
            }
            out.sort();
            out
        };
        for round in 0..14 {
            settle();
            let cached = capture(&root, &mut store, Some(&opts));
            assert_eq!(cached, reference(&root), "seed {seed} round {round}");
            let again = capture(&root, &mut store, Some(&opts));
            assert_eq!(again, cached);

            for _ in 0..6 {
                let all = files(&root);
                if all.is_empty() {
                    break;
                }
                let target = all[rng.below(all.len() as u64) as usize].clone();
                let keep_mtime = rng.below(2) == 0;
                let is_plain = std::fs::symlink_metadata(&target)
                    .map(|m| m.is_file())
                    .unwrap_or(false);
                let stamp = is_plain.then(|| mtime(&target));
                match rng.below(8) {
                    0 | 1 => {
                        // Same-size rewrite.
                        if let Ok(old_bytes) = std::fs::read(&target) {
                            let mut bytes = old_bytes;
                            if !bytes.is_empty() {
                                let at = rng.below(bytes.len() as u64) as usize;
                                bytes[at] = b'A' + rng.below(26) as u8;
                            }
                            if is_plain {
                                std::fs::write(&target, bytes).unwrap();
                            }
                        }
                    }
                    2 => {
                        // Different-size rewrite.
                        if is_plain {
                            let n = rng.below(40) as usize;
                            std::fs::write(&target, vec![b'x' + (rng.below(3) as u8); n]).unwrap();
                        }
                    }
                    3 => {
                        let _ = std::fs::remove_file(&target);
                    }
                    4 => {
                        let name = format!("d{}/n{}.txt", rng.below(4), rng.below(50));
                        let dest = root.join(name);
                        let _ = std::fs::write(dest, format!("new {}", rng.below(5)));
                    }
                    5 => {
                        if is_plain {
                            let mode = [0o644, 0o600, 0o755][rng.below(3) as usize];
                            let _ = std::fs::set_permissions(
                                &target,
                                std::fs::Permissions::from_mode(mode),
                            );
                        }
                    }
                    6 => {
                        // Replace by a symlink, or a file by rename-over.
                        if rng.below(2) == 0 {
                            let _ = std::fs::remove_file(&target);
                            let _ = std::os::unix::fs::symlink("d0", &target);
                        } else if is_plain {
                            let size = std::fs::metadata(&target).unwrap().len() as usize;
                            let incoming = root.join("incoming.tmp");
                            std::fs::write(&incoming, vec![b'r'; size]).unwrap();
                            if let Some(s) = stamp {
                                set_mtime(&incoming, s);
                            }
                            std::fs::rename(&incoming, &target).unwrap();
                        }
                    }
                    _ => {
                        // Touch only.
                        if is_plain {
                            set_mtime(&target, SystemTime::now());
                        }
                    }
                }
                if keep_mtime {
                    if let (Some(s), true) = (stamp, is_plain) {
                        if target.exists() && !target.is_symlink() {
                            set_mtime(&target, s);
                        }
                    }
                }
            }
        }
    }
}

// ----------------------------------------------------- parallel + stability

#[test]
fn parallel_capture_is_deterministic_and_exact() {
    let base = TempDir::new("parallel");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let mut expected = Vec::new();
    for i in 0..400 {
        let dir = root.join(format!("dir{:02}", i % 17));
        std::fs::create_dir_all(&dir).unwrap();
        let body = format!("file {i} {}", "z".repeat(i % 50));
        std::fs::write(dir.join(format!("f{i:03}")), &body).unwrap();
        expected.push((
            format!("dir{:02}/f{i:03}", i % 17),
            sha256_hex(body.as_bytes()),
        ));
    }
    expected.sort();
    for round in 0..3 {
        let payload = capture(&root, &mut CountingSink::default(), None);
        let entries = payload.as_object().unwrap().get("entries").unwrap();
        let got: Vec<(String, String)> = entries
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let e = e.as_object().unwrap();
                (
                    e.get("path").unwrap().as_str().unwrap().to_string(),
                    e.get("hash").unwrap().as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(got, expected, "round {round}");
    }
}

/// Appends to the victim after every hashing pass: the file never settles.
struct AlwaysChanging {
    path: PathBuf,
    fired: AtomicUsize,
}

impl RaceProbe for AlwaysChanging {
    fn on_hashed(&self, rel: &str) {
        if rel == "d0/f0.txt" {
            self.fired.fetch_add(1, Ordering::SeqCst);
            let mut f = OpenOptions::new().append(true).open(&self.path).unwrap();
            f.write_all(b"+").unwrap();
        }
    }
}

#[test]
fn the_stable_capture_law_still_refuses_with_the_cache_enabled() {
    let base = TempDir::new("stable");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 4);
    let opts = options(base.path());
    settle();
    // Warm the cache, then edit the victim. Every source is still read.
    let mut sink = CountingSink::default();
    capture(&root, &mut sink, Some(&opts));
    std::fs::write(root.join("d0/f0.txt"), "different\n").unwrap();

    let probe = AlwaysChanging {
        path: root.join("d0/f0.txt"),
        fired: AtomicUsize::new(0),
    };
    let rooted = StdRootedDir::open(&root).unwrap();
    let err = capture_files_cached(&root, &rooted, request(), &mut sink, &probe, Some(&opts))
        .unwrap_err();
    assert_eq!(err.code, "files/changed-during-capture");
    assert_eq!(probe.fired.load(Ordering::SeqCst), 3);
}

// ------------------------------------------------------------- diff path

#[test]
fn hash_files_cached_preserves_identical_rows_and_detects_edits() {
    let base = TempDir::new("hashfiles");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    tree(&root, 10);
    let victim = root.join("d0").join("f0.txt");
    set_mtime(&victim, old());
    let opts = options(base.path());
    let id = identity(&root);
    let rooted = StdRootedDir::open(&root).unwrap();
    let paths: Vec<String> = (0..10)
        .map(|i| format!("d{}/f{i}.txt", i % 4))
        .chain(["gone.txt".to_string()])
        .collect();
    let truth = |paths: &[String]| -> Vec<Option<String>> {
        paths
            .iter()
            .map(|p| std::fs::read(root.join(p)).ok().map(|b| sha256_hex(&b)))
            .collect()
    };
    let run = || -> Vec<Option<String>> {
        hash_files_cached(
            &root,
            &rooted,
            &paths,
            ByteBudget::FILES_CONTENT,
            &id,
            Some(&opts),
        )
        .into_iter()
        .map(|r| r.unwrap())
        .collect()
    };
    settle();
    assert_eq!(run(), truth(&paths));
    let written = std::fs::metadata(&opts.path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(run(), truth(&paths));
    assert_eq!(
        std::fs::metadata(&opts.path).unwrap().modified().unwrap(),
        written,
        "a fresh hash pass with identical rows does not rewrite the cache"
    );

    let forged = mtime(&victim);
    std::fs::write(&victim, "CONTENT of file 0\n").unwrap();
    set_mtime(&victim, forged);
    assert_eq!(run(), truth(&paths), "forged same-size edit is caught");
}

#[test]
fn a_warm_cache_never_bypasses_the_current_hash_budget() {
    let base = TempDir::new("hashbudget");
    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let victim = root.join("file.txt");
    std::fs::write(&victim, b"current file content").unwrap();
    let opts = options(base.path());
    let id = identity(&root);
    let rooted = StdRootedDir::open(&root).unwrap();
    let paths = vec!["file.txt".to_string()];
    settle();
    let warm = hash_files_cached(
        &root,
        &rooted,
        &paths,
        ByteBudget::FILES_CONTENT,
        &id,
        Some(&opts),
    );
    assert_eq!(
        warm[0].as_ref().unwrap().as_deref(),
        Some(sha256_hex(b"current file content").as_str())
    );
    let stamp = StatStamp::of(&std::fs::metadata(&victim).unwrap()).unwrap();
    assert!(
        StatCache::load(&opts, &id)
            .lookup("file.txt", &stamp)
            .is_some(),
        "the historical candidate must exist, so this exercises the old skip-read branch"
    );

    for supplied_stamps in [false, true] {
        // Restore the warmed rows: a refused read may prune its cache row.
        let _ = hash_files_cached(
            &root,
            &rooted,
            &paths,
            ByteBudget::FILES_CONTENT,
            &id,
            Some(&opts),
        );
        let stamps = [Some(stamp)];
        let outcomes = hash_files_cached_stamped(
            &root,
            &rooted,
            &paths,
            supplied_stamps.then_some(stamps.as_slice()),
            ByteBudget::custom("files-content", 1),
            &id,
            Some(&opts),
        );
        assert_eq!(outcomes[0].as_ref().unwrap_err().code, "fs/budget-exceeded");
    }
}
