use super::*;
use crate::classify::Policy;
use crate::observe::observe_files;
use checkpoint_capture::{Boundary, IgnoreSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

struct Temp(PathBuf);

impl Temp {
    fn new(label: &str) -> Temp {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-ws-witness-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Temp(path)
    }

    /// `age`: how long ago the mtime is set (None: leave it fresh).
    fn write(&self, rel: &str, body: &str, age: Option<u64>) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        if let Some(secs) = age {
            set_mtime(&path, SystemTime::now() - Duration::from_secs(secs));
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn set_mtime(path: &Path, when: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

fn walk(root: &Path) -> Walked {
    let rooted = PlatformRootedDir::open(root).unwrap();
    let policy = Policy {
        ignore: IgnoreSet::none(),
        boundary: Boundary::new(root),
    };
    observe_files(&rooted, &policy).unwrap()
}

fn digests(files: &[(&str, &str)]) -> HashMap<String, String> {
    files
        .iter()
        .map(|(p, body)| {
            (
                p.to_string(),
                checkpoint_format::sha256_hex(body.as_bytes()),
            )
        })
        .collect()
}

fn run(temp: &Temp, known: &Known) -> Result<Removed, CheckpointError> {
    let dir = PlatformRootedDir::open(&temp.0).unwrap();
    remove_known(&dir, known, &mut |_| {})
}

#[test]
fn every_name_of_a_hard_linked_file_is_removed_though_each_unlink_moves_the_others_ctime() {
    let t = Temp::new("hardlink");
    t.write("a.txt", "shared\n", Some(3600));
    for n in 0..4 {
        std::fs::hard_link(t.0.join("a.txt"), t.0.join(format!("l{n}.txt"))).unwrap();
    }
    let hashes = digests(&[("a.txt", "shared\n")]);
    let mut all = hashes.clone();
    for n in 0..4 {
        all.insert(format!("l{n}.txt"), hashes["a.txt"].clone());
    }
    let known = Known::from_walk(&walk(&t.0), &all);
    let removed = run(&t, &known).unwrap();
    assert_eq!(removed.files, 5);
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
}

#[test]
fn without_a_digest_a_hard_link_sibling_cannot_be_proven_and_stops_the_delete() {
    let t = Temp::new("hardlink-nohash");
    t.write("a.txt", "shared\n", Some(3600));
    std::fs::hard_link(t.0.join("a.txt"), t.0.join("b.txt")).unwrap();
    let known = Known::from_walk(&walk(&t.0), &HashMap::new());
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    // Nothing was removed blind: every file needs its digest.
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 2);
}

#[test]
fn a_same_size_write_that_keeps_the_mtime_is_caught_by_re_reading_the_content() {
    // Only the change time moves, which a hard link's sibling going
    // moves too. The digest settles it.
    let t = Temp::new("same-tick");
    t.write("notes.md", "notes\n", Some(3600));
    let mtime = std::fs::metadata(t.0.join("notes.md"))
        .unwrap()
        .modified()
        .unwrap();
    let known = Known::from_walk(&walk(&t.0), &digests(&[("notes.md", "notes\n")]));
    std::fs::write(t.0.join("notes.md"), "NOTES\n").unwrap();
    set_mtime(&t.0.join("notes.md"), mtime);
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert_eq!(
        std::fs::read_to_string(t.0.join("notes.md")).unwrap(),
        "NOTES\n"
    );
}

#[test]
fn a_just_written_file_is_compared_with_its_digest_and_goes_when_it_matches() {
    let t = Temp::new("fresh");
    t.write("fresh.txt", "fresh\n", None);
    let known = Known::from_walk(&walk(&t.0), &digests(&[("fresh.txt", "fresh\n")]));
    // Unchanged: the content agrees and the file goes.
    run(&t, &known).unwrap();
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);

    // No digest to compare with: never removed blind.
    let t = Temp::new("fresh-nohash");
    t.write("fresh.txt", "fresh\n", None);
    let known = Known::from_walk(&walk(&t.0), &HashMap::new());
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(t.0.join("fresh.txt").exists());
}

/// The walk as the verifying one saw it, made to have begun long after
/// every time in it: under the old rule (hash only inside the racy margin
/// of the walk) each file here would have been accepted on its stamp.
fn walked_long_after(root: &Path) -> Walked {
    let mut walked = walk(root);
    let newest = walked
        .entries
        .iter()
        .filter_map(|e| e.stamp.map(|s| s.newest_ns()))
        .max()
        .unwrap();
    walked.started_at_ns = newest + 3_600_000_000_000;
    walked
}

/// H75: a stamp that has not moved since the verifying walk is no proof
/// that the bytes have not (a store through a shared mapping into a page
/// that is already dirty moves neither time). Here the stamp is EXACTLY
/// the one the walk recorded, and old; the rescue holds other bytes. The
/// content, read on the handle before the unlink, stops the delete, and
/// the file is put back as it is.
#[test]
fn an_unmoved_stamp_is_not_proof_the_bytes_are_the_rescued_ones() {
    let t = Temp::new("unmoved");
    t.write("db.bin", "SECOND", Some(3600));
    let known = Known::from_walk(&walked_long_after(&t.0), &digests(&[("db.bin", "FIRST!")]));
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(err.message.contains("db.bin"), "{}", err.message);
    assert_eq!(
        std::fs::read_to_string(t.0.join("db.bin")).unwrap(),
        "SECOND"
    );
    // Nothing is left at a private name: the entry went back.
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 1);
}

/// However old its stamp, a file the rescue manifest has no digest for is
/// never removed on the stamp alone; with its digest it goes.
#[test]
fn an_old_file_without_a_digest_is_never_removed_on_its_stamp_alone() {
    let t = Temp::new("old");
    t.write("old.txt", "old\n", Some(3600));
    let walked = walked_long_after(&t.0);
    let err = run(&t, &Known::from_walk(&walked, &HashMap::new())).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(t.0.join("old.txt").exists());
    let known = Known::from_walk(&walked, &digests(&[("old.txt", "old\n")]));
    run(&t, &known).unwrap();
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
}
