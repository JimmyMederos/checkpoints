use super::*;
use crate::classify::Policy;
use crate::observe::observe_files;
use checkpoint_capture::{Boundary, IgnoreSet};
use std::path::{Path, PathBuf};

struct Temp(PathBuf);

impl Temp {
    fn new(label: &str) -> Temp {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-ws-known-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Temp(path)
    }

    /// Write a file, then age its mtime by an hour, so a later rewrite
    /// differs from it whatever the filesystem's timestamp granularity
    /// (a coarse clock would otherwise let a rewrite in the same tick
    /// look untouched, and the test would flake).
    fn write(&self, rel: &str, body: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The walk a reclaim proves the tree with, over `.ckptignore` = `target/`.
fn walk(root: &Path) -> Walked {
    let rooted = PlatformRootedDir::open(root).unwrap();
    let policy = Policy {
        ignore: IgnoreSet::from_text("target/\n"),
        boundary: Boundary::new(root),
    };
    observe_files(&rooted, &policy).unwrap()
}

/// The digest of every file under `root` (what the rescue manifest holds):
/// the delete compares every file's content with these before it unlinks.
fn digests_of(root: &Path) -> HashMap<String, String> {
    fn visit(root: &Path, here: &Path, out: &mut HashMap<String, String>) {
        for entry in std::fs::read_dir(here).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                visit(root, &entry.path(), out);
            } else if kind.is_file() {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let bytes = std::fs::read(entry.path()).unwrap();
                out.insert(rel, checkpoint_format::sha256_hex(&bytes));
            }
        }
    }
    let mut out = HashMap::new();
    visit(root, root, &mut out);
    out
}

fn standard(label: &str) -> Temp {
    let t = Temp::new(label);
    t.write("src/lib.rs", "pub fn a() {}\n");
    t.write("docs/notes.md", "notes\n");
    t.write("target/debug/app", "binary");
    t.write(".git/HEAD", "ref: refs/heads/main\n");
    t.write(".checkpoint-workspace", "{}");
    t
}

fn run(temp: &Temp, known: &Known) -> Result<Removed, CheckpointError> {
    let dir = PlatformRootedDir::open(&temp.0).unwrap();
    remove_known(&dir, known, &mut |_| {})
}

/// A recycle's selective removal: only the chosen files go (each through
/// the last look), the kept ones stay, an emptied directory that is not
/// kept goes, ignored roots and `.git` are never entered; a file the walk
/// did not see, or a kept one that changed, stops it and is kept.
#[test]
fn a_selection_removes_only_what_was_chosen_and_stops_on_anything_new() {
    let t = standard("selected");
    t.write("notes/HANDOFF.md", "handoff\n");
    t.write(".env", "SECRET=1\n");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    let remove: HashSet<String> = ["notes/HANDOFF.md", ".env", "docs/notes.md"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let keep_dirs: HashSet<String> = ["src", "docs"].into_iter().map(str::to_string).collect();
    let selected = known.selected(remove.clone(), keep_dirs.clone(), &output());
    let removed = run(&t, &selected).unwrap();
    assert_eq!(removed.files, 3);
    assert_eq!(
        left(&t),
        [
            ".checkpoint-workspace",
            ".git/HEAD",
            "src/lib.rs",
            "target/debug/app"
        ]
    );
    assert!(
        t.0.join("docs").is_dir(),
        "a kept directory stays though empty"
    );
    assert!(!t.0.join("notes").exists(), "an emptied one goes");

    // Something new after the walk: kept, and nothing else goes.
    let t = standard("selected-new");
    t.write(".env", "SECRET=1\n");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    t.write("src/zz-late.rs", "late\n");
    let selected = known.selected(
        [".env".to_string(), "src/lib.rs".to_string()]
            .into_iter()
            .collect(),
        keep_dirs.clone(),
        &output(),
    );
    let err = run(&t, &selected).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(t.0.join("src/zz-late.rs").is_file());

    // A kept file that changed after the walk: stops, kept.
    let t = standard("selected-changed");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    std::fs::write(t.0.join("src/lib.rs"), "pub fn b() {}\n").unwrap();
    let selected = known.selected(
        ["docs/notes.md".to_string()].into_iter().collect(),
        keep_dirs.clone(),
        &output(),
    );
    let err = run(&t, &selected).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert_eq!(
        std::fs::read_to_string(t.0.join("src/lib.rs")).unwrap(),
        "pub fn b() {}\n"
    );
}

fn output() -> IgnoreSet {
    IgnoreSet::from_text("target/\n")
}

/// What the ignore rules match is build output also when it came after the
/// walk: carried as it is, an empty folder too, and not asked about. An empty
/// folder with a name of Git's is no build output: it goes, as its folder does.
#[test]
fn a_selection_carries_build_output_that_came_after_the_walk() {
    let t = standard("selected-late-output");
    t.write("notes/HANDOFF.md", "handoff\n");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    t.write("notes/target/late.o", "late\n");
    std::fs::create_dir_all(t.0.join("docs/target")).unwrap();
    std::fs::create_dir_all(t.0.join("old/.git")).unwrap();
    std::fs::create_dir_all(t.0.join("docs/.cache")).unwrap();
    let remove = ["notes/HANDOFF.md".to_string()].into_iter().collect();
    let hidden = IgnoreSet::from_text("target/\n.*\n");
    let selected = known.selected(remove, HashSet::new(), &hidden);
    assert_eq!(selected.folder("notes/target"), None);
    assert_eq!(selected.folder("docs/.cache"), None);
    assert_eq!(selected.folder("old/.git"), Some(true));
    assert_eq!(selected.folder("target"), None);
    assert_eq!(
        known
            .selected(HashSet::new(), ["src".into()].into(), &output())
            .folder("src"),
        Some(false)
    );
    run(&t, &selected).unwrap();
    assert!(t.0.join("notes/target/late.o").is_file());
    assert!(t.0.join("docs/target").is_dir() && t.0.join("docs/.cache").is_dir());
    assert!(!t.0.join("old").exists());
    assert!(!t.0.join("notes/HANDOFF.md").exists());
}

fn left(temp: &Temp) -> Vec<String> {
    let mut out = Vec::new();
    fn walk_dir(root: &Path, here: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(here).unwrap() {
            let entry = entry.unwrap();
            let rel = entry
                .path()
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if entry.file_type().unwrap().is_dir() {
                walk_dir(root, &entry.path(), out);
            } else {
                out.push(rel);
            }
        }
    }
    walk_dir(&temp.0, &temp.0, &mut out);
    out.sort();
    out
}

#[test]
fn exactly_what_was_verified_ignored_or_approved_is_removed() {
    let t = standard("exact");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    let removed = run(&t, &known).unwrap();
    assert!(left(&t).is_empty());
    // 2 data files + target/debug/app + .git/HEAD + the marker.
    assert_eq!(removed.files, 5);
}

#[test]
fn a_file_created_after_the_walk_stops_the_delete_and_survives() {
    let t = standard("created");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    t.write("src/new.rs", "written late\n");
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(err.message.contains("src/new.rs"), "{}", err.message);
    assert!(left(&t).contains(&"src/new.rs".to_string()));
    assert_eq!(
        std::fs::read_to_string(t.0.join("src/new.rs")).unwrap(),
        "written late\n"
    );
}

#[test]
fn a_known_file_that_changed_stops_the_delete_whatever_its_size() {
    // Same size, so a size check alone would pass it: the stamp's
    // mtime/ctime/inode catch it.
    let t = standard("changed");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    std::fs::write(t.0.join("docs/notes.md"), "NOTES\n").unwrap();
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(err.message.contains("docs/notes.md"), "{}", err.message);
    assert_eq!(
        std::fs::read_to_string(t.0.join("docs/notes.md")).unwrap(),
        "NOTES\n"
    );
}

#[test]
fn a_known_file_replaced_by_another_with_the_same_content_stops_the_delete() {
    let t = standard("replaced");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    std::fs::remove_file(t.0.join("docs/notes.md")).unwrap();
    t.write("docs/notes.md", "notes\n");
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(left(&t).contains(&"docs/notes.md".to_string()));
}

#[test]
fn a_link_is_recognised_by_its_target() {
    let t = standard("link");
    std::os::unix::fs::symlink("src/lib.rs", t.0.join("alias")).unwrap();
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    std::fs::remove_file(t.0.join("alias")).unwrap();
    std::os::unix::fs::symlink("elsewhere", t.0.join("alias")).unwrap();
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(err.message.contains("alias"), "{}", err.message);
    assert!(std::fs::symlink_metadata(t.0.join("alias")).is_ok());
}

#[test]
fn anything_beneath_an_ignored_root_goes_without_accounting() {
    let t = standard("ignored");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    t.write("target/late/obj.o", "late build output");
    std::fs::create_dir_all(t.0.join("target/empty-late")).unwrap();
    let removed = run(&t, &known).unwrap();
    assert!(left(&t).is_empty());
    assert!(removed.files >= 6);
}

#[test]
fn a_new_empty_directory_carries_no_data_and_goes() {
    let t = standard("emptydir");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    std::fs::create_dir_all(t.0.join("src/fresh/deeper")).unwrap();
    run(&t, &known).unwrap();
    assert!(left(&t).is_empty());
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
}

#[test]
fn metadata_that_arrives_beneath_an_ignored_root_stops_the_delete() {
    for name in [".git", ".jj", ".sl", ".checkpoint-workspace"] {
        let t = standard("late-meta");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        t.write(&format!("target/late/lib/{name}"), "x");
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify", "{name}");
        assert!(
            err.message.contains(&format!("target/late/lib/{name}")),
            "{name}"
        );
        assert!(
            t.0.join(format!("target/late/lib/{name}")).exists(),
            "{name}"
        );
    }
    // A store beneath an ignored root, too.
    let t = standard("late-store");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    t.write("target/late/s/store.json", "{}");
    for sub in ["heads", "records", "objects"] {
        std::fs::create_dir_all(t.0.join("target/late/s").join(sub)).unwrap();
    }
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(err.message.contains("target/late/s"), "{}", err.message);
}

#[test]
fn only_the_approved_protected_metadata_is_removable() {
    // The root's own `.git` and the marker were approved by the plan.
    // A nested repository the walk meets now was not.
    let t = standard("protected");
    t.write("vendor/dep/.git/HEAD", "ref: refs/heads/main\n");
    t.write("vendor/dep/lib.c", "int x;\n");
    let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(left(&t).contains(&"vendor/dep/.git/HEAD".to_string()));
}

#[test]
fn without_a_stat_identity_a_file_is_recognised_by_its_digest() {
    // Where the platform gives no stat tuple (Windows), the digest the
    // rescue manifest holds stands in for it, re-computed on the file.
    let t = standard("content");
    let mut walked = walk(&t.0);
    for entry in &mut walked.entries {
        entry.stamp = None;
    }
    let digest = |body: &str| checkpoint_format::sha256_hex(body.as_bytes());
    let hashes: HashMap<String, String> = [
        ("src/lib.rs".to_string(), digest("pub fn a() {}\n")),
        ("docs/notes.md".to_string(), digest("notes\n")),
    ]
    .into();
    let known = Known::from_walk(&walked, &hashes);
    // Unchanged: removed.
    run(&t, &known).unwrap();
    assert!(left(&t).is_empty());

    // Same size, different bytes: stopped.
    let t = standard("content-changed");
    let mut walked = walk(&t.0);
    for entry in &mut walked.entries {
        entry.stamp = None;
    }
    let known = Known::from_walk(&walked, &hashes);
    std::fs::write(t.0.join("docs/notes.md"), "NOTES\n").unwrap();
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(left(&t).contains(&"docs/notes.md".to_string()));

    // No stamp and no digest: it can never be proven, so it is never removed.
    let t = standard("content-unknown");
    let mut walked = walk(&t.0);
    for entry in &mut walked.entries {
        entry.stamp = None;
    }
    let known = Known::from_walk(&walked, &HashMap::new());
    let err = run(&t, &known).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify");
    assert!(
        left(&t).contains(&"src/lib.rs".to_string())
            || left(&t).contains(&"docs/notes.md".to_string())
    );
}
