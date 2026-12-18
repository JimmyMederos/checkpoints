//! W27 on Windows: the contents walk unlinks a junction as the link it is.
//! The backend's unlink used to open it as a non-directory, which NTFS
//! refuses for a directory junction, so a failed `ws new`'s staging (which
//! git may have filled with a directory link) could not be removed.

use super::*;

#[test]
fn a_junction_in_disposable_contents_is_unlinked_and_its_target_kept() {
    let base = std::env::temp_dir().join(format!("ckpt-ws-delete-junction-{}", std::process::id()));
    let staging = base.join("staging");
    let outside = base.join("outside");
    std::fs::create_dir_all(staging.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
    std::fs::write(staging.join("sub").join("f.txt"), b"staged").unwrap();
    std::fs::write(outside.join("keep.txt"), b"OUTSIDE").unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(staging.join("sub").join("jn"))
        .arg(&outside)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");

    let dir = PlatformRootedDir::open(&staging).unwrap();
    let removed = remove_contents(&dir, &mut |_| {});
    let left: Vec<_> = std::fs::read_dir(&staging).unwrap().collect();
    let kept = std::fs::read(outside.join("keep.txt"));
    // Unlink any junction a failure left before removing the scratch tree.
    let _ = std::fs::remove_dir(staging.join("sub").join("jn"));
    let _ = std::fs::remove_dir_all(&base);
    removed.unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(kept.unwrap(), b"OUTSIDE");
}

/// A scratch folder under the temp directory, removed (read-only attributes
/// cleared first) even when an assertion fails.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let path = std::env::temp_dir().join(format!(
            "ckpt-ws-remove-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::process::Command::new("attrib")
            .args(["-R", "/S", "/D"])
            .arg(self.0.join("*"))
            .output();
        // `\\?\` so that `CON` and `trail.` left by a failing test go too.
        let _ = checkpoint_testdir::remove_tree(std::path::Path::new(&format!(
            r"\\?\{}",
            self.0.display()
        )));
    }
}

fn set_readonly(path: &std::path::Path) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(path, permissions).unwrap();
}

fn verbatim(path: &std::path::Path) -> std::path::PathBuf {
    std::path::PathBuf::from(format!(r"\\?\{}", path.display()))
}

/// What a removal of everything beneath `tree` with `ignored` as the only
/// ignored roots (and nothing rescued) does.
fn remove_ignored(tree: &std::path::Path, ignored: &[&str]) -> Result<Removed, CheckpointError> {
    let known = Known {
        ignored: ignored.iter().map(|s| s.to_string()).collect(),
        ..Known::default()
    };
    let dir = PlatformRootedDir::open(tree).unwrap();
    remove_known(&dir, &known, &mut |_| {})
}

/// B6a: a workspace removal deletes read-only files and read-only
/// directories (the read-only pack files in `.git/objects`, a tool's
/// read-only cache). It used to stop at the first with access denied.
#[test]
fn read_only_files_and_directories_go_in_a_workspace_removal() {
    let scratch = Scratch::new("readonly");
    let tree = scratch.path().join("tree");
    std::fs::create_dir_all(tree.join("rodir").join("deeper")).unwrap();
    std::fs::write(tree.join("ro.txt"), b"read only").unwrap();
    std::fs::write(tree.join("rodir").join("deeper").join("pack"), b"pack").unwrap();
    set_readonly(&tree.join("ro.txt"));
    set_readonly(&tree.join("rodir").join("deeper").join("pack"));
    set_readonly(&tree.join("rodir").join("deeper"));
    set_readonly(&tree.join("rodir"));

    let dir = PlatformRootedDir::open(&tree).unwrap();
    let removed =
        remove_contents(&dir, &mut |_| {}).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert_eq!((removed.files, removed.dirs), (2, 2));
    let left: Vec<_> = std::fs::read_dir(&tree).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

/// B6a in project data: a rescued read-only file goes through the last look
/// at its content and is deleted (`IGNORE_READONLY` on the very handle the
/// look was made through).
#[test]
fn a_read_only_rescued_file_goes_after_the_last_look() {
    let scratch = Scratch::new("readonly-data");
    let tree = scratch.path().join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("data.txt"), b"rescued bytes").unwrap();
    let hash = {
        let file = std::fs::File::open(tree.join("data.txt")).unwrap();
        checkpoint_reconcile::execute::hash_open_file(&file)
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    set_readonly(&tree.join("data.txt"));
    let known = Known {
        files: HashMap::from([(
            "data.txt".to_string(),
            Witness::Content {
                hash,
                size: b"rescued bytes".len() as u64,
            },
        )]),
        ..Known::default()
    };
    let dir = PlatformRootedDir::open(&tree).unwrap();
    let removed = remove_known(&dir, &known, &mut |_| {})
        .unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert_eq!(removed.files, 1);
    assert!(!tree.join("data.txt").exists());
}

/// B6f: names the kernel lists in an ignored region are removed as listed:
/// `CON`, `trail.` and a directory `d.` under `node_modules/x` go, which the
/// checked path names refused (a portable path cannot spell them). In
/// project data such a name still refuses, as capture does.
#[test]
fn reserved_and_trailing_dot_names_go_in_an_ignored_region_only() {
    let scratch = Scratch::new("names");
    let tree = scratch.path().join("tree");
    let x = tree.join("node_modules").join("x");
    std::fs::create_dir_all(&x).unwrap();
    let vx = verbatim(&x);
    std::fs::write(vx.join("CON"), b"con").unwrap();
    std::fs::write(vx.join("trail."), b"dot").unwrap();
    std::fs::create_dir(vx.join("d.")).unwrap();
    std::fs::write(vx.join("d.").join("aux.c"), b"aux").unwrap();

    let removed = remove_ignored(&tree, &["node_modules"])
        .unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert_eq!((removed.files, removed.dirs), (3, 3));
    assert!(std::fs::read_dir(&tree).unwrap().next().is_none());

    // Project data: the same name is refused and kept.
    std::fs::write(verbatim(&tree).join("CON"), b"data").unwrap();
    let refused = remove_ignored(&tree, &[]).unwrap_err();
    assert_eq!(refused.code, "fs/path-invalid", "{}", refused.message);
    assert!(std::fs::metadata(verbatim(&tree).join("CON")).is_ok());
}

/// B6d (D7): a case-sensitive directory anywhere in the tree stops the
/// removal before anything in it is touched; so does a case-sensitive tree.
#[test]
fn a_case_sensitive_directory_is_refused_and_kept() {
    let scratch = Scratch::new("casesens");
    let tree = scratch.path().join("tree");
    let cs = tree.join("target").join("cs");
    std::fs::create_dir_all(&cs).unwrap();
    let set = std::process::Command::new("fsutil")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&cs)
        .arg("enable")
        .output()
        .unwrap();
    if !set.status.success() {
        eprintln!(
            "SKIP-LOUD: `fsutil file setCaseSensitiveInfo` failed ({}); the case-sensitive \
             removal leg did not run",
            String::from_utf8_lossy(&set.stdout).trim()
        );
        return;
    }
    std::fs::write(cs.join("a.txt"), b"a").unwrap();
    std::fs::write(cs.join("A.txt"), b"A").unwrap();
    let refused = remove_ignored(&tree, &["target"]).unwrap_err();
    assert_eq!(
        refused.code, "fs/case-sensitive-directory",
        "{}",
        refused.message
    );
    assert_eq!(std::fs::read(cs.join("a.txt")).unwrap(), b"a");
    assert_eq!(std::fs::read(cs.join("A.txt")).unwrap(), b"A");

    // The tree itself.
    let refused = remove_ignored(&cs, &[]).unwrap_err();
    assert_eq!(
        refused.code, "fs/case-sensitive-directory",
        "{}",
        refused.message
    );
    assert_eq!(std::fs::read(cs.join("a.txt")).unwrap(), b"a");
    // Disposable contents are not a workspace tree, but every directory in
    // them is checked as it is opened.
    let dir = PlatformRootedDir::open(&tree).unwrap();
    let refused = remove_contents(&dir, &mut |_| {}).unwrap_err();
    assert_eq!(
        refused.code, "fs/case-sensitive-directory",
        "{}",
        refused.message
    );
    assert_eq!(std::fs::read(cs.join("A.txt")).unwrap(), b"A");
    // So are disposable contents whose own top is one: its direct files
    // used to go before anything looked at it.
    let dir = PlatformRootedDir::open(&cs).unwrap();
    let refused = remove_contents(&dir, &mut |_| {});
    assert_eq!(std::fs::read(cs.join("a.txt")).unwrap(), b"a");
    assert_eq!(std::fs::read(cs.join("A.txt")).unwrap(), b"A");
    assert_eq!(refused.unwrap_err().code, "fs/case-sensitive-directory");
    let _ = std::process::Command::new("fsutil")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&cs)
        .arg("disable")
        .output();
}

/// B6a, B6e for the emptied tree itself, the last step of a reclaim: a
/// read-only one goes (it used to stop there with access denied), and a
/// named stream on it is counted with its contents'.
#[test]
fn a_read_only_emptied_tree_goes_and_its_own_stream_is_counted() {
    let scratch = Scratch::new("root");
    let tree = scratch.path().join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(scratch.path().join("tree:notes"), b"a stream").unwrap();
    set_readonly(&tree);
    let parent = PlatformRootedDir::open(scratch.path()).unwrap();
    let mut removed = Removed::default();
    removed
        .remove_root(&parent, "tree")
        .unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert!(!tree.exists());
    assert_eq!(removed.with_streams, 1);
}

/// `IGNORE_READONLY` deletes a read-only file without clearing the
/// attribute, which belongs to the file, not to the name: another hard link
/// of it outside the tree stays read-only, with its bytes.
#[test]
fn a_hard_link_outside_keeps_its_read_only_attribute() {
    let scratch = Scratch::new("hardlink");
    let tree = scratch.path().join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let outside = scratch.path().join("outside.txt");
    std::fs::write(&outside, b"shared").unwrap();
    std::fs::hard_link(&outside, tree.join("inside.txt")).unwrap();
    set_readonly(&outside);
    let dir = PlatformRootedDir::open(&tree).unwrap();
    let removed =
        remove_contents(&dir, &mut |_| {}).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert_eq!(removed.files, 1);
    assert!(!tree.join("inside.txt").exists());
    assert!(std::fs::metadata(&outside)
        .unwrap()
        .permissions()
        .readonly());
    assert_eq!(std::fs::read(&outside).unwrap(), b"shared");
}

/// D9 (B6b): a tree under a folder that carries a cloud file's mark (here
/// the offline attribute, which a person may set; a real sync root needs a
/// sync provider registered with the system) is not removed: a delete in a
/// sync root reaches the cloud.
#[test]
fn a_tree_under_a_cloud_marked_folder_is_refused_and_kept() {
    let scratch = Scratch::new("cloud");
    let marked = scratch.path().join("marked");
    let tree = marked.join("tree");
    // Under an ignored root: nothing would stop its removal but the mark.
    std::fs::create_dir_all(tree.join("target")).unwrap();
    std::fs::write(tree.join("target").join("a.txt"), b"a").unwrap();
    let set = |attributes: &str| {
        let script = format!(
            "(Get-Item -LiteralPath '{}').Attributes = '{attributes}'",
            marked.display()
        );
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    set("Directory, Offline");
    let refused = remove_ignored(&tree, &["target"]);
    set("Directory");
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, "fs/cloud-sync-root", "{}", refused.message);
    assert!(refused.message.contains("marked"), "{}", refused.message);
    assert_eq!(
        std::fs::read(tree.join("target").join("a.txt")).unwrap(),
        b"a"
    );
    // Unmarked, it goes.
    remove_ignored(&tree, &["target"]).unwrap();
    assert!(!tree.join("target").exists());
}

/// B6e: named data streams other than `Zone.Identifier` go with their file
/// unrescued; the removal counts the entries that carried them, so the
/// caller can say so (HAZARDS W7).
#[test]
fn entries_with_named_streams_are_counted() {
    let scratch = Scratch::new("streams");
    let tree = scratch.path().join("tree");
    let target = tree.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("side.txt"), b"main").unwrap();
    std::fs::write(target.join("side.txt:notes"), b"a stream").unwrap();
    std::fs::write(target.join("web.txt"), b"main").unwrap();
    std::fs::write(target.join("web.txt:Zone.Identifier"), b"[ZoneTransfer]").unwrap();
    std::fs::write(target.join("plain.txt"), b"main").unwrap();
    let removed =
        remove_ignored(&tree, &["target"]).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert_eq!(removed.files, 3);
    assert_eq!(removed.with_streams, 1);
}
