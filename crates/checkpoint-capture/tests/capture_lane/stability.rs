//! Stable-read retries, same-length rewrites and publication integrity.

use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use checkpoint_capture::{MemorySink, RaceProbe, MAX_CAPTURE_FILE_BYTES};
use checkpoint_format::JsonValue;
use checkpoint_fs::StdRootedDir;

use super::support::{sha256_hex, TempDir};

/// Test seam for the stability protocol: appends one byte to the watched
/// file after hashing, `mutations_left` times — a deterministic stand-in for
/// a racing writer acting between observations.
struct MutatingProbe {
    root: PathBuf,
    rel: &'static str,
    mutations_left: Cell<u32>,
}

impl MutatingProbe {
    fn appending(root: &Path, rel: &'static str, times: u32) -> Self {
        MutatingProbe {
            root: root.to_path_buf(),
            rel,
            mutations_left: Cell::new(times),
        }
    }
}

impl RaceProbe for MutatingProbe {
    fn on_hashed(&self, rel: &str) {
        if rel == self.rel && self.mutations_left.get() > 0 {
            self.mutations_left.set(self.mutations_left.get() - 1);
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(self.root.join(rel))
                .unwrap();
            f.write_all(b"x").unwrap();
        }
    }
}

/// One mid-read mutation → the round is discarded and RETRIED; the published
/// size/hash describe the SECOND (stable) observation, i.e. the length
/// actually hashed.
#[test]
fn stability_protocol_retries_a_single_race_then_succeeds() {
    let base = TempDir::new("retry");
    let root_path = base.path();
    std::fs::write(root_path.join("watched.txt"), b"hello").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let probe = MutatingProbe::appending(root_path, "watched.txt", 1);
    let captured = checkpoint_capture::read_for_capture(
        &root,
        "watched.txt",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap();

    // The mutation landed after the FIRST hash; the recorded facts come from
    // the second round: size = length actually hashed (6), not walk-time 5.
    assert_eq!(captured.size, 6, "{captured:?}");
    assert_eq!(captured.hash, sha256_hex(b"hellox"));
    assert_eq!(
        sink.blobs.get(&captured.hash).map(Vec::as_slice),
        Some(b"hellox".as_slice())
    );
}

/// A writer that races EVERY round drives the bounded retry to refusal:
/// `files/changed-during-capture`, naming the path, publishing NOTHING.
#[test]
fn stability_protocol_refuses_after_bounded_retries() {
    let base = TempDir::new("unstable");
    let root_path = base.path();
    std::fs::write(root_path.join("hot.txt"), b"hot").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let probe = MutatingProbe::appending(root_path, "hot.txt", u32::MAX);
    let err = checkpoint_capture::read_for_capture(
        &root,
        "hot.txt",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap_err();
    assert_eq!(err.code, "files/changed-during-capture", "{err}");
    assert_eq!(err.detail.get("path"), Some(&JsonValue::from("hot.txt")));
    // Never publish inconsistent metadata: zero blobs left the protocol.
    assert!(sink.blobs.is_empty(), "{:?}", sink.blobs.keys());
}

/// Shrink mid-hash (window (d), the other direction): a writer truncates
/// between hash end and re-inspection → the round is discarded and retried;
/// the published pair describes the stable second round.
#[test]
fn shrink_mid_hash_is_detected_and_retried() {
    struct TruncatingProbe {
        root: PathBuf,
        rel: &'static str,
        fired: Cell<bool>,
    }
    impl RaceProbe for TruncatingProbe {
        fn on_hashed(&self, rel: &str) {
            if rel == self.rel && !self.fired.get() {
                self.fired.set(true);
                let f = std::fs::OpenOptions::new()
                    .write(true)
                    .open(self.root.join(rel))
                    .unwrap();
                f.set_len(3).unwrap(); // 8 bytes hashed → 8 ≠ 3 on obs 2
            }
        }
    }

    let base = TempDir::new("shrink");
    let root_path = base.path();
    std::fs::write(root_path.join("cut.txt"), b"12345678").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let probe = TruncatingProbe {
        root: root_path.to_path_buf(),
        rel: "cut.txt",
        fired: Cell::new(false),
    };
    let captured = checkpoint_capture::read_for_capture(
        &root,
        "cut.txt",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap();

    assert_eq!(captured.size, 3, "{captured:?}");
    assert_eq!(captured.hash, sha256_hex(b"123"));
    assert_eq!(
        sink.blobs.get(&captured.hash).map(Vec::as_slice),
        Some(b"123".as_slice())
    );
}

// ------------------------------------------------- hostile boundary pins

/// Rewrite `path` in place with `bytes` (same length) and move its mtime to
/// `stamp_secs` after the epoch. An ordinary write already moves mtime and
/// ctime, but only to the filesystem's timestamp granularity; setting mtime
/// explicitly makes the change visible on every filesystem, so the tests
/// below are deterministic. A write inside one timestamp tick that leaves
/// the tuple unchanged is H131's documented residual, not tested here.
fn rewrite_in_place(path: &Path, bytes: &[u8], stamp_secs: u64) {
    use std::io::Seek;
    let mut f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.seek(std::io::SeekFrom::Start(0)).unwrap();
    f.write_all(bytes).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(stamp_secs))
        .unwrap();
    f.sync_all().unwrap();
}

/// WINDOW (b), H131 — a same-length in-place rewrite between the two
/// observations of one round. Before H131 only dev/ino/len were compared,
/// so the round counted as stable and its bytes were published: a rewrite
/// landing part-way through the read published bytes that never existed on
/// disk together (reproduced 19/20 with a 32 MiB file rewritten
/// all-'a'/all-'b'). The probe writes after the last byte is hashed and
/// before the same handle is re-inspected: the same interval a mid-read
/// write lands in, and the comparison does not care where in the interval
/// it landed. The changed stat tuple makes the round unstable; the retry
/// reads the settled content.
#[test]
fn same_length_in_place_rewrite_mid_read_is_detected_and_retried() {
    struct InPlaceRewriteProbe {
        root: PathBuf,
        rel: &'static str,
        rounds: Cell<u32>,
    }
    impl RaceProbe for InPlaceRewriteProbe {
        fn on_hashed(&self, rel: &str) {
            if rel == self.rel {
                self.rounds.set(self.rounds.get() + 1);
                if self.rounds.get() == 1 {
                    // SAME length: AAAA -> XXXX.
                    rewrite_in_place(&self.root.join(rel), b"XXXX", 1_000_000);
                }
            }
        }
    }

    let base = TempDir::new("inplace");
    let root_path = base.path();
    std::fs::write(root_path.join("swap.bin"), b"AAAA").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let probe = InPlaceRewriteProbe {
        root: root_path.to_path_buf(),
        rel: "swap.bin",
        rounds: Cell::new(0),
    };
    let captured = checkpoint_capture::read_for_capture(
        &root,
        "swap.bin",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap();

    assert_eq!(
        captured.hash,
        sha256_hex(b"XXXX"),
        "a round whose stat tuple changed is never published; the retry reads \
         what is on disk now ({captured:?})"
    );
    assert_eq!(probe.rounds.get(), 2, "exactly one retry");
    assert_eq!(captured.size, 4);
    assert_eq!(
        sink.blobs.len(),
        1,
        "only the stable round reached the sink"
    );
    assert_eq!(
        sink.blobs.get(&captured.hash).map(Vec::as_slice),
        Some(b"XXXX".as_slice())
    );

    // The buffered read the parallel pipeline uses takes the same decision.
    probe.rounds.set(0);
    std::fs::write(root_path.join("swap.bin"), b"AAAA").unwrap();
    let buffered = checkpoint_capture::stable_read::read_buffered(
        &root,
        "swap.bin",
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap();
    assert_eq!(buffered.bytes, b"XXXX");
    assert_eq!(buffered.hash, sha256_hex(b"XXXX"));
    assert_eq!(probe.rounds.get(), 2);
}

/// H131's bound: a writer that rewrites the file in place, at the same
/// length, during every round never gets a round published; the capture
/// refuses after the bounded attempts, naming the path.
#[test]
fn same_length_in_place_rewrite_every_round_refuses() {
    struct EveryRoundProbe {
        root: PathBuf,
        rel: &'static str,
        rounds: Cell<u32>,
    }
    impl RaceProbe for EveryRoundProbe {
        fn on_hashed(&self, rel: &str) {
            if rel == self.rel {
                let round = self.rounds.get() + 1;
                self.rounds.set(round);
                let bytes: &[u8] = if round % 2 == 1 { b"BBBB" } else { b"AAAA" };
                rewrite_in_place(&self.root.join(rel), bytes, 1_000_000 + u64::from(round));
            }
        }
    }

    let base = TempDir::new("inplace-every");
    let root_path = base.path();
    std::fs::write(root_path.join("busy.bin"), b"AAAA").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let probe = EveryRoundProbe {
        root: root_path.to_path_buf(),
        rel: "busy.bin",
        rounds: Cell::new(0),
    };
    let err = checkpoint_capture::read_for_capture(
        &root,
        "busy.bin",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap_err();
    assert_eq!(err.code, "files/changed-during-capture", "{err}");
    assert_eq!(err.detail.get("path"), Some(&JsonValue::from("busy.bin")));
    assert_eq!(
        probe.rounds.get(),
        checkpoint_capture::stable_read::MAX_STABILITY_ATTEMPTS
    );
    assert!(sink.blobs.is_empty(), "{:?}", sink.blobs.keys());
}

/// Path-level inode swap AFTER open (rename/replace keeping the path),
/// injected at the same seam. The held descriptor still names the OLD
/// inode, whose dev/ino/len cannot change. Since H131 observation 2 also
/// compares the full stat tuple, and replacing the name drops the old
/// inode's link count, which moves its ctime: the round is discarded and
/// the retry opens the replacement. That ctime move is Linux behavior, not
/// a POSIX promise — the module doc's scope note still treats path-level
/// movement after open as outside the handle-scoped contract. Either way
/// what is published is a COMPLETE, internally consistent image of one
/// inode.
#[test]
fn inode_swap_mid_hash_publishes_one_complete_inode_image() {
    struct InodeSwapProbe {
        root: PathBuf,
        rel: &'static str,
        replacement: &'static [u8],
        rounds: Cell<u32>,
    }
    impl RaceProbe for InodeSwapProbe {
        fn on_hashed(&self, rel: &str) {
            if rel == self.rel {
                self.rounds.set(self.rounds.get() + 1);
                if self.rounds.get() == 1 {
                    let tmp = self.root.join(format!("{rel}.replacement"));
                    std::fs::write(&tmp, self.replacement).unwrap();
                    std::fs::rename(&tmp, self.root.join(rel)).unwrap();
                }
            }
        }
    }

    let base = TempDir::new("inode-swap");
    let root_path = base.path();
    std::fs::write(root_path.join("live.dat"), b"OLD-INODE-BYTES").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let probe = InodeSwapProbe {
        root: root_path.to_path_buf(),
        rel: "live.dat",
        replacement: b"REPLACED!",
        rounds: Cell::new(0),
    };
    let captured = checkpoint_capture::read_for_capture(
        &root,
        "live.dat",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &probe,
    )
    .unwrap();

    // The unlink moved the old inode's ctime; the retry read the inode the
    // path names now — consistent pair:
    assert_eq!(probe.rounds.get(), 2, "the swapped round was retried");
    assert_eq!(captured.size, 9, "{captured:?}");
    assert_eq!(captured.hash, sha256_hex(b"REPLACED!"));
    let blob = sink.blobs.get(&captured.hash).expect("blob published");
    assert_eq!(blob.len() as u64, captured.size);
    assert_eq!(sha256_hex(blob), captured.hash);
    assert_eq!(sink.blobs.len(), 1);
}

/// WINDOW (c): modification AFTER close/publish. The source is overwritten
/// once the capture has finished; the PUBLISHED pair stays verifiable —
/// blob bytes re-hash to the manifest hash and match the recorded size.
/// Integrity of published data is unaffected by later disk mutation.
#[test]
fn post_publish_disk_modification_leaves_the_published_pair_verifiable() {
    let base = TempDir::new("post-publish");
    let root_path = base.path();
    std::fs::write(root_path.join("kept.txt"), b"published bytes").unwrap();

    let root = StdRootedDir::open(root_path).unwrap();
    let mut sink = MemorySink::default();
    let captured = checkpoint_capture::read_for_capture(
        &root,
        "kept.txt",
        &mut sink,
        MAX_CAPTURE_FILE_BYTES,
        &(),
    )
    .unwrap();

    // AFTER publish: clobber the source out from under the entry.
    std::fs::write(root_path.join("kept.txt"), b"TAMPERED AFTER THE FACT").unwrap();

    // The published pair is untouched by the tampering:
    let blob = sink.blobs.get(&captured.hash).expect("published blob");
    assert_eq!(blob.as_slice(), b"published bytes");
    assert_eq!(blob.len() as u64, captured.size);
    assert_eq!(sha256_hex(blob), captured.hash);
    assert_ne!(
        std::fs::read(root_path.join("kept.txt")).unwrap(),
        b"published bytes"
    );
}
