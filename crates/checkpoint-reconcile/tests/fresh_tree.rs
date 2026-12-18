//! The fresh-tree materializer (`checkpoint_reconcile::fresh`): a new
//! directory comes out byte for byte, mode for mode and link for link what
//! the manifest says, whatever the thread count; a damaged blob, an existing
//! target or a name rule refuses with no target and no staging left; a
//! protected path is never written.
#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{error, sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::{NameSemantics, StdRootedDir};
use checkpoint_reconcile::{
    fresh_plan, materialize_new_tree, stage_new_tree, BlobSource, Boundary, Durability,
    FreshOptions, ManifestEntry, Rehashing, TreeManifest, FRESH_STAGING_PREFIX,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> TempDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "checkpoint-fresh-{}-{}-{label}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

#[derive(Default)]
struct MapBlobs(HashMap<String, Vec<u8>>);

impl BlobSource for &MapBlobs {
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        self.0.get(hash.as_str()).cloned().ok_or_else(|| {
            error::refusal(
                "cas/missing-object",
                "object not present in the store",
                JsonObject::from([("hash", JsonValue::Str(hash.as_str().to_string()))]),
            )
        })
    }
}

/// A tree: files with varied sizes and modes (executables, group-writable,
/// read-only, empty), deep and wide directories, links (relative, absolute,
/// dangling, escaping, to a directory) and names that are unusual but valid
/// on POSIX (spaces, non-ASCII, a tab, leading dashes and dots).
fn fixture() -> (MapBlobs, TreeManifest) {
    let mut blobs = MapBlobs::default();
    let mut entries = Vec::new();
    let mut file = |path: String, body: Vec<u8>, mode: u32| {
        let hash = sha256_hex(&body);
        blobs.0.insert(hash.clone(), body.clone());
        entries.push(ManifestEntry::File {
            path,
            hash: Some(hash),
            size: Some(body.len() as u64),
            mode: Some(mode),
        });
    };
    for i in 0..300usize {
        let body: Vec<u8> = (0..(i * 131) % 9000)
            .map(|b| ((b * 7 + i) % 251) as u8)
            .collect();
        let mode = match i % 5 {
            0 => 0o755,
            1 => 0o664,
            2 => 0o444,
            3 => 0o600,
            _ => 0o644,
        };
        file(format!("src/m{}/n{}/f{i}.rs", i % 9, i % 4), body, mode);
    }
    file("README.md".into(), b"hello\n".to_vec(), 0o644);
    file("empty".into(), Vec::new(), 0o644);
    file("bin/tool".into(), b"#!/bin/sh\necho hi\n".to_vec(), 0o755);
    file("odd names/sp ace.txt".into(), b"space".to_vec(), 0o644);
    file(
        "odd names/ünïcödé-名前.txt".into(),
        b"unicode".to_vec(),
        0o644,
    );
    file("odd names/tab\there".into(), b"tab".to_vec(), 0o644);
    file("odd names/-dash".into(), b"dash".to_vec(), 0o644);
    file("odd names/.hidden".into(), b"dot".to_vec(), 0o644);
    file(
        (0..30)
            .map(|d| format!("d{d}"))
            .collect::<Vec<_>>()
            .join("/")
            + "/deep.txt",
        b"deep".to_vec(),
        0o644,
    );
    let mut link = |path: &str, target: &str| {
        entries.push(ManifestEntry::Link {
            path: path.into(),
            target: target.into(),
        })
    };
    link("links/rel", "../README.md");
    link("links/abs", "/etc/hostname");
    link("links/dangling", "no/such/file");
    link("links/escape", "../../../../../../outside");
    link("links/dir", "../src");
    link("only-links/a", "x");
    entries.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a.path(), b.path()));
    let manifest = TreeManifest::new(Some("r2-test".into()), Vec::new(), None, entries).unwrap();
    (blobs, manifest)
}

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    File { bytes: Vec<u8>, mode: u32 },
    Link(String),
    Dir,
}

/// Everything under `root`, by relative path, without following links.
fn snapshot(root: &Path) -> BTreeMap<String, Seen> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Seen>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.insert(rel, Seen::Link(target.to_string_lossy().into_owned()));
            } else if meta.is_dir() {
                out.insert(rel, Seen::Dir);
                walk(root, &path, out);
            } else {
                out.insert(
                    rel,
                    Seen::File {
                        bytes: std::fs::read(&path).unwrap(),
                        mode: meta.permissions().mode() & 0o7777,
                    },
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// What the manifest says the tree is: its entries, and the directories
/// their paths name (manifests record no other directories).
fn expected(manifest: &TreeManifest, blobs: &MapBlobs) -> BTreeMap<String, Seen> {
    let mut out = BTreeMap::new();
    for entry in manifest.entries() {
        let mut path = entry.path();
        while let Some((parent, _)) = path.rsplit_once('/') {
            out.insert(parent.to_string(), Seen::Dir);
            path = parent;
        }
        match entry {
            ManifestEntry::File {
                path, hash, mode, ..
            } => {
                out.insert(
                    path.clone(),
                    Seen::File {
                        bytes: blobs.0[hash.as_ref().unwrap()].clone(),
                        mode: mode.unwrap(),
                    },
                );
            }
            ManifestEntry::Link { path, target } => {
                out.insert(path.clone(), Seen::Link(target.clone()));
            }
        }
    }
    out
}

fn options(threads: usize) -> FreshOptions {
    FreshOptions {
        threads,
        ..FreshOptions::default()
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_new_tree_is_exactly_the_manifest_whatever_the_thread_count() {
    let (blobs, manifest) = fixture();
    let want = expected(&manifest, &blobs);
    for threads in [1, 2, 8, 33] {
        for durability in [Durability::Durable, Durability::Recreatable] {
            let tmp = TempDir::new("exact");
            let parent = StdRootedDir::open(&tmp.0).unwrap();
            let report = materialize_new_tree(
                &parent,
                "out",
                &manifest,
                &Rehashing(&blobs),
                &FreshOptions {
                    durability,
                    ..options(threads)
                },
            )
            .unwrap();
            assert_eq!(snapshot(&tmp.0.join("out")), want, "threads {threads}");
            assert_eq!(names_in(&tmp.0), vec!["out"], "no staging is left");
            assert_eq!(report.files, 309);
            assert_eq!(report.links, 6);
            assert_eq!(report.synced, durability == Durability::Durable);
            assert_eq!(report.staging_left, None);
        }
    }
}

#[test]
fn modes_are_the_manifests_whatever_the_umask() {
    // The umask strips bits a create call asks for; the writer sets them
    // again on the open handle. (The umask is process-wide: this test only
    // reads it back, the materializer must cope with whatever it is.)
    let (blobs, manifest) = fixture();
    let tmp = TempDir::new("umask");
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    materialize_new_tree(&parent, "out", &manifest, &Rehashing(&blobs), &options(4)).unwrap();
    let seen = snapshot(&tmp.0.join("out"));
    let Seen::File { mode, .. } = &seen["src/m1/n1/f1.rs"] else {
        panic!("a file")
    };
    assert_eq!(*mode, 0o664, "group write survives a 022 or 002 umask");
    let Seen::File { mode, .. } = &seen["bin/tool"] else {
        panic!("a file")
    };
    assert_eq!(*mode, 0o755);
}

#[test]
fn a_damaged_blob_fails_and_leaves_no_target_and_no_staging() {
    let (mut blobs, manifest) = fixture();
    // One object's bytes no longer hash to their address.
    let victim = match &manifest.entries()[150] {
        ManifestEntry::File { hash, .. } => hash.clone().unwrap(),
        ManifestEntry::Link { .. } => unreachable!(),
    };
    blobs.0.get_mut(&victim).unwrap().push(b'!');
    for threads in [1, 8] {
        let tmp = TempDir::new("damaged");
        let parent = StdRootedDir::open(&tmp.0).unwrap();
        let err = materialize_new_tree(
            &parent,
            "out",
            &manifest,
            &Rehashing(&blobs),
            &options(threads),
        )
        .unwrap_err();
        assert_eq!(err.code, "cas/corrupt-object", "{err:?}");
        assert!(names_in(&tmp.0).is_empty(), "{:?}", names_in(&tmp.0));
    }
    // A missing one too.
    blobs.0.remove(&victim);
    let tmp = TempDir::new("missing");
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    let err = materialize_new_tree(&parent, "out", &manifest, &Rehashing(&blobs), &options(8))
        .unwrap_err();
    assert_eq!(err.code, "cas/missing-object");
    assert!(names_in(&tmp.0).is_empty());
}

#[test]
fn an_existing_target_of_any_kind_is_refused_untouched() {
    let (blobs, manifest) = fixture();
    let tmp = TempDir::new("exists");
    std::fs::create_dir(tmp.0.join("emptydir")).unwrap();
    std::fs::write(tmp.0.join("file"), b"keep").unwrap();
    std::os::unix::fs::symlink(tmp.0.join("elsewhere"), tmp.0.join("link")).unwrap();
    std::os::unix::fs::symlink("/nonexistent", tmp.0.join("dangling")).unwrap();
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    for name in ["emptydir", "file", "link", "dangling"] {
        let err = materialize_new_tree(&parent, name, &manifest, &Rehashing(&blobs), &options(4))
            .unwrap_err();
        assert_eq!(err.code, "materialize/target-exists", "{name}");
    }
    assert_eq!(
        names_in(&tmp.0),
        vec!["dangling", "emptydir", "file", "link"]
    );
    assert!(names_in(&tmp.0.join("emptydir")).is_empty());
    assert_eq!(std::fs::read(tmp.0.join("file")).unwrap(), b"keep");
    assert!(
        !tmp.0.join("elsewhere").exists(),
        "the link was not followed"
    );
    // Not one name: refused before anything.
    for bad in ["a/b", "..", "", "/abs"] {
        assert!(
            materialize_new_tree(&parent, bad, &manifest, &Rehashing(&blobs), &options(4)).is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn a_target_that_appears_while_staged_wins_and_nothing_is_replaced() {
    let (blobs, manifest) = fixture();
    let tmp = TempDir::new("appears");
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    let staged =
        stage_new_tree(&parent, "out", &manifest, &Rehashing(&blobs), &options(4)).unwrap();
    assert!(staged.staging_name().starts_with(FRESH_STAGING_PREFIX));
    std::fs::create_dir(tmp.0.join("out")).unwrap();
    std::fs::write(tmp.0.join("out/theirs"), b"theirs").unwrap();
    let err = staged.place().unwrap_err();
    assert_eq!(err.code, "materialize/target-appeared");
    assert_eq!(names_in(&tmp.0), vec!["out"], "the staging was removed");
    assert_eq!(names_in(&tmp.0.join("out")), vec!["theirs"]);
}

#[test]
fn a_dropped_staged_tree_is_removed() {
    let (blobs, manifest) = fixture();
    let tmp = TempDir::new("dropped");
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    let staged =
        stage_new_tree(&parent, "out", &manifest, &Rehashing(&blobs), &options(4)).unwrap();
    let name = staged.staging_name().to_string();
    assert!(tmp.0.join(&name).join("tree/README.md").exists());
    let mode = std::fs::metadata(tmp.0.join(&name))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700, "the staging container is private");
    drop(staged);
    assert!(names_in(&tmp.0).is_empty());
}

#[test]
fn a_parent_moved_or_replaced_by_a_link_while_staged_refuses_and_places_nothing() {
    // Containment: once the parent is held, renaming it (or putting a link
    // where it was) redirects no write; and the tree is not placed into a
    // directory its path no longer names.
    let (blobs, manifest) = fixture();
    let tmp = TempDir::new("moved");
    std::fs::create_dir(tmp.0.join("parent")).unwrap();
    std::fs::create_dir(tmp.0.join("decoy")).unwrap();
    let parent = StdRootedDir::open(&tmp.0.join("parent")).unwrap();
    let staged =
        stage_new_tree(&parent, "out", &manifest, &Rehashing(&blobs), &options(4)).unwrap();
    std::fs::rename(tmp.0.join("parent"), tmp.0.join("moved")).unwrap();
    std::os::unix::fs::symlink(tmp.0.join("decoy"), tmp.0.join("parent")).unwrap();
    let err = staged.place().unwrap_err();
    assert_eq!(err.code, "materialize/parent-moved");
    assert!(
        names_in(&tmp.0.join("decoy")).is_empty(),
        "nothing followed the link"
    );
    assert!(
        names_in(&tmp.0.join("moved")).is_empty(),
        "staging removed, nothing placed"
    );
}

#[test]
fn protected_paths_are_never_written_and_are_reported() {
    let mut blobs = MapBlobs::default();
    let body = b"data".to_vec();
    let hash = sha256_hex(&body);
    blobs.0.insert(hash.clone(), body);
    let file = |path: &str| ManifestEntry::File {
        path: path.into(),
        hash: Some(hash.clone()),
        size: Some(4),
        mode: Some(0o644),
    };
    let manifest = TreeManifest::new(
        None,
        Vec::new(),
        None,
        vec![file(".git/config"), file("a.txt"), file("sub/.git/HEAD")],
    )
    .unwrap();
    let tmp = TempDir::new("protected");
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    let report =
        materialize_new_tree(&parent, "out", &manifest, &Rehashing(&blobs), &options(2)).unwrap();
    assert_eq!(names_in(&tmp.0.join("out")), vec!["a.txt"]);
    assert_eq!(report.files, 1);
    let inert: Vec<&str> = report.inert.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(inert, vec![".git/config", "sub/.git/HEAD"]);
    assert!(matches!(report.inert[0].1, Boundary::ProtectedName(_)));
}

#[test]
fn name_rules_of_the_destination_refuse_before_anything_is_written() {
    let mut blobs = MapBlobs::default();
    let hash = sha256_hex(b"x");
    blobs.0.insert(hash.clone(), b"x".to_vec());
    let file = |path: &str| ManifestEntry::File {
        path: path.into(),
        hash: Some(hash.clone()),
        size: Some(1),
        mode: None,
    };
    // W23: an 8.3 alias of `.git` on a filesystem with Win32 rules.
    let alias = TreeManifest::new(None, Vec::new(), None, vec![file("GIT~1/hooks/x")]).unwrap();
    assert_eq!(
        fresh_plan(&alias, NameSemantics::STRICTEST)
            .unwrap_err()
            .code,
        "files/short-name-alias"
    );
    // W24: two spellings of one name on a case-insensitive one.
    let case = TreeManifest::new(None, Vec::new(), None, vec![file("A"), file("a")]).unwrap();
    let folding = NameSemantics {
        case_insensitive: true,
        ..NameSemantics::default()
    };
    assert_eq!(
        fresh_plan(&case, folding).unwrap_err().code,
        "files/case-collision"
    );
    // Exact POSIX: both are plain project data.
    assert!(fresh_plan(&case, NameSemantics::default()).is_ok());
    // `.GIT` folds onto `.git` where names fold: inert, not written.
    let upper = TreeManifest::new(None, Vec::new(), None, vec![file(".GIT/config")]).unwrap();
    let plan = fresh_plan(&upper, folding).unwrap();
    assert!(plan.effects.is_empty());
    assert_eq!(
        fresh_plan(&upper, NameSemantics::default())
            .unwrap()
            .effects
            .len(),
        1
    );
}

#[test]
fn a_small_memory_budget_still_writes_everything() {
    let (blobs, manifest) = fixture();
    let tmp = TempDir::new("budget");
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    materialize_new_tree(
        &parent,
        "out",
        &manifest,
        &Rehashing(&blobs),
        &FreshOptions {
            bytes_in_flight: 1,
            ..options(8)
        },
    )
    .unwrap();
    assert_eq!(snapshot(&tmp.0.join("out")), expected(&manifest, &blobs));
}

#[test]
fn a_blob_over_the_cap_is_refused_before_it_is_written() {
    let (blobs, manifest) = fixture();
    let tmp = TempDir::new("cap");
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    let err = materialize_new_tree(
        &parent,
        "out",
        &manifest,
        &Rehashing(&blobs),
        &FreshOptions {
            max_blob_bytes: 100,
            ..options(4)
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "reconcile/blob-too-large");
    assert!(names_in(&tmp.0).is_empty());
}

/// Review item 3: a path under another entry (a link or a file named `a`
/// and a file `a/x`) made the directory pass create `a`, then failed with a
/// raw EEXIST and left the staging behind. Refused typed in the plan, before
/// anything is created.
#[test]
fn a_path_under_another_entry_is_refused_before_anything_is_written() {
    let mut blobs = MapBlobs::default();
    let hash = sha256_hex(b"x");
    blobs.0.insert(hash.clone(), b"x".to_vec());
    let file = |path: &str| ManifestEntry::File {
        path: path.into(),
        hash: Some(hash.clone()),
        size: Some(1),
        mode: Some(0o644),
    };
    let link = ManifestEntry::Link {
        path: "a".into(),
        target: "/tmp".into(),
    };
    for entries in [vec![link, file("a/x")], vec![file("a"), file("a/b/x")]] {
        let manifest = TreeManifest::new(None, Vec::new(), None, entries).unwrap();
        assert_eq!(
            fresh_plan(&manifest, NameSemantics::default())
                .unwrap_err()
                .code,
            "materialize/path-under-entry"
        );
        let tmp = TempDir::new("under");
        let parent = StdRootedDir::open(&tmp.0).unwrap();
        let err = materialize_new_tree(&parent, "out", &manifest, &Rehashing(&blobs), &options(4))
            .unwrap_err();
        assert_eq!(err.code, "materialize/path-under-entry");
        assert!(names_in(&tmp.0).is_empty(), "{:?}", names_in(&tmp.0));
    }
}

/// Review item 4: the memory budget reserved the manifest's size claim, so a
/// claim of 0 (or none) let every thread hold a whole blob regardless of
/// `bytes_in_flight`. A claim that disagrees with the object is refused; an
/// object with no claim reserves the cap.
#[test]
fn a_size_claim_that_disagrees_with_the_object_is_refused() {
    let mut blobs = MapBlobs::default();
    let mut entries = Vec::new();
    for i in 0..16u8 {
        let body = vec![i; 64 * 1024];
        let hash = sha256_hex(&body);
        blobs.0.insert(hash.clone(), body);
        entries.push(ManifestEntry::File {
            path: format!("f{i:02}"),
            hash: Some(hash),
            size: Some(0),
            mode: None,
        });
    }
    let manifest = TreeManifest::new(None, Vec::new(), None, entries.clone()).unwrap();
    let tmp = TempDir::new("size-lie");
    let parent = StdRootedDir::open(&tmp.0).unwrap();
    let err = materialize_new_tree(
        &parent,
        "out",
        &manifest,
        &Rehashing(&blobs),
        &FreshOptions {
            bytes_in_flight: 1,
            ..options(8)
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "materialize/size-mismatch");
    assert!(names_in(&tmp.0).is_empty());
    // No claim at all: written, one at a time under a 1-byte budget.
    let unclaimed: Vec<ManifestEntry> = entries
        .into_iter()
        .map(|e| match e {
            ManifestEntry::File {
                path, hash, mode, ..
            } => ManifestEntry::File {
                path,
                hash,
                size: None,
                mode,
            },
            other => other,
        })
        .collect();
    let manifest = TreeManifest::new(None, Vec::new(), None, unclaimed).unwrap();
    let report = materialize_new_tree(
        &parent,
        "ok",
        &manifest,
        &Rehashing(&blobs),
        &FreshOptions {
            bytes_in_flight: 1,
            ..options(8)
        },
    )
    .unwrap();
    assert_eq!(report.files, 16);
}
