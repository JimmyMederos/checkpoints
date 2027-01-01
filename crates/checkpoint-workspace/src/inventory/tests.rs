use super::*;
use checkpoint_testdir::TestDir;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

fn git(root: &Path, args: &[&str]) {
    crate::git::run_configured(
        root,
        &[
            "core.hooksPath=/dev/null",
            "user.name=Tester",
            "user.email=tester@example.invalid",
            "commit.gpgsign=false",
        ],
        args,
    )
    .unwrap_or_else(|e| panic!("{args:?}: {}", e.reason()));
}

struct World {
    base: TestDir,
    project: Project,
    tree: PathBuf,
}

impl World {
    fn new() -> Self {
        let base = TestDir::new("ckpt-inventory");
        let dir = base.join("main");
        let tree = base.join("agent one");
        fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join(".gitignore"), "target/\n.env\n").unwrap();
        fs::write(dir.join("tracked"), "base\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "initial"]);
        git(
            &dir,
            &["worktree", "add", "-qb", "topic", tree.to_str().unwrap()],
        );
        let common = dir.join(".git");
        World {
            base,
            project: Project { dir, common },
            tree,
        }
    }

    fn facts(&self) -> Facts {
        inspect(&self.project, &self.tree).unwrap()
    }

    fn output(&self) -> PathBuf {
        let root = self.tree.join("target");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        root
    }
}

#[test]
fn bom_policy_identity_agrees_with_reclaim_for_both_sources() {
    let w = World::new();
    let text = "\u{feff}private/\n";
    let want = format!("bom-sha256:{}", sha256_hex(text.as_bytes()));
    for root in [&w.project.dir, &w.tree] {
        fs::write(root.join(IGNORE_FILE), text).unwrap();
        assert_eq!(w.facts().policy_hash.as_deref(), Some(want.as_str()));
        let resolved = policy::resolve(root, &w.project.dir.join(".checkpoints")).unwrap();
        assert_eq!(resolved.hash.as_deref(), Some(want.as_str()));
    }
}

#[test]
fn unreadable_policy_blocks_output_detection_even_before_the_first_save() {
    let w = World::new();
    let output = w.output();
    for path in [w.project.dir.join(IGNORE_FILE), w.tree.join(IGNORE_FILE)] {
        fs::write(&path, b"\xff\xfet\0").unwrap();
        let err = inspect(&w.project, &w.tree).unwrap_err();
        assert!(
            err.contains(&path.display().to_string()) && err.contains("UTF-8"),
            "{err}"
        );
        assert!(output.exists());
        fs::write(&path, "").unwrap();
    }
}

#[test]
fn inspect_a_tree_without_a_store_and_keep_both_ignored_and_untracked_notes() {
    let w = World::new();
    let output = w.output();
    fs::write(output.join("object"), [3; 16384]).unwrap();
    fs::write(w.tree.join(".env"), "dummy").unwrap();
    fs::write(w.tree.join("handoff.md"), "note").unwrap();
    fs::write(w.tree.join("tracked"), "local changes").unwrap();
    let admin = worktree::linked(&w.tree).unwrap().unwrap().git_dir;
    let index = fs::read(admin.join("index")).unwrap();
    let a = w.facts();
    assert!(a.unknown.is_empty(), "{a:?}");
    assert_eq!((a.modified, a.untracked, a.ignored), (1, 1, 1));
    assert_eq!(a.rescue_files, 4);
    assert_eq!(a.excluded.len(), 1);
    assert_eq!(a.excluded[0].path, "target");
    assert_eq!(a.excluded[0].source, "cachedir-tag");
    assert_eq!(a.output_bytes, a.excluded[0].allocated_bytes);
    assert_eq!(
        a.output_bytes,
        blocks(&output.join("object")) + blocks(&output.join("CACHEDIR.TAG"))
    );
    assert!(!w.project.dir.join(".checkpoints").exists());
    assert!(!w.tree.join(MARKER_FILE).exists());
    assert!(!admin.join("ckpt-id").exists());
    assert_eq!(fs::read(admin.join("index")).unwrap(), index);
    fs::write(w.tree.join(MARKER_FILE), "a new marker").unwrap();
    assert_eq!(a.fingerprint, w.facts().fingerprint);
    fs::write(w.tree.join("handoff.md"), "a different note").unwrap();
    assert_ne!(a.fingerprint, w.facts().fingerprint);
}

fn blocks(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().blocks() * 512
}

fn commit_fixture(w: &World, name: &str) -> PathBuf {
    let root = w.tree.join(name);
    for folder in ["heads", "objects", "records"] {
        fs::create_dir_all(root.join(folder)).unwrap();
        fs::write(root.join(folder).join("item"), b"sample").unwrap();
    }
    fs::write(root.join("store.json"), b"{}").unwrap();
    git(&w.tree, &["add", "."]);
    git(&w.tree, &["commit", "-qm", "versioned example"]);
    root
}

#[test]
fn exact_committed_layouts_are_counted_as_rescued_project_files() {
    let w = World::new();
    let before = w.facts();
    let first = commit_fixture(&w, "a sample");
    commit_fixture(&w, "a sample 2");
    let f = w.facts();
    assert!(!f.nested && f.unknown.is_empty(), "{f:?}");
    assert_eq!(f.tracked_stores, 2);
    assert_eq!(f.rescue_files, before.rescue_files + 8);
    assert_eq!(f.rescue_bytes, before.rescue_bytes + 40);
    let dirty = first.join("objects/item");
    fs::write(&dirty, b"change").unwrap();
    let changed = w.facts();
    assert_eq!(changed.nested_path.as_deref(), Some("a sample"));
    assert_ne!(changed.fingerprint, f.fingerprint);
    fs::remove_file(&dirty).unwrap();
    assert!(w.facts().nested);
    fs::write(&dirty, b"sample").unwrap();
    assert!(!w.facts().nested);
    fs::rename(first.join("heads"), w.base.join("heads")).unwrap();
    assert!(w.facts().nested);
    fs::rename(w.base.join("heads"), first.join("heads")).unwrap();
    fs::hard_link(&dirty, w.base.join("other")).unwrap();
    assert!(w.facts().nested);
    fs::remove_file(&dirty).unwrap();
    symlink(w.base.join("other"), &dirty).unwrap();
    assert!(w.facts().nested);
}

#[test]
fn verification_checks_raw_bytes_file_modes_and_a_shared_limit() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let root = commit_fixture(&w, "example");
    let file = root.join("objects/item");
    git(&w.tree, &["config", "core.filemode", "false"]);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(w.facts().nested);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(w.tree.join(".gitattributes"), "example/objects/item text\n").unwrap();
    fs::write(&file, b"same\n").unwrap();
    git(&w.tree, &["add", "."]);
    git(&w.tree, &["commit", "-qm", "normalize endings"]);
    fs::write(&file, b"same\r\n").unwrap();
    assert!(w.facts().nested);
    fs::write(&file, b"same\n").unwrap();
    assert!(!w.facts().nested);
    let other = commit_fixture(&w, "second");
    for dir in [&root, &other] {
        fs::File::create(dir.join("records/item"))
            .unwrap()
            .set_len(4 << 20)
            .unwrap();
    }
    git(&w.tree, &["add", "."]);
    git(&w.tree, &["commit", "-qm", "over the aggregate limit"]);
    let facts = w.facts();
    assert_eq!(facts.tracked_stores, 1);
    assert_eq!(facts.nested_path.as_deref(), Some("second"));
}

#[test]
fn a_clean_git_status_cannot_excuse_hidden_files_exclusions_or_metadata() {
    let w = World::new();
    let root = commit_fixture(&w, "example");
    let extra = root.join("objects/.env");
    fs::write(&extra, "private").unwrap();
    assert!(w.facts().nested);
    fs::remove_file(&extra).unwrap();
    for path in ["empty", ".git", ".checkpoints"] {
        fs::create_dir(root.join(path)).unwrap();
        assert!(w.facts().nested, "{path}");
        fs::remove_dir(root.join(path)).unwrap();
    }
    fs::write(w.tree.join(IGNORE_FILE), "example/records/\n").unwrap();
    assert!(w.facts().nested);
    fs::remove_file(w.tree.join(IGNORE_FILE)).unwrap();
    assert!(!w.facts().nested);
    git(
        &w.tree,
        &["update-index", "--assume-unchanged", "example/objects/item"],
    );
    assert!(w.facts().nested);
}

#[test]
fn unknown_entry_types_cannot_hide_an_untracked_store_or_a_bare_repository() {
    let w = World::new();
    let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
    let root = commit_fixture(&w, "tracked example");
    assert_eq!(w.facts().tracked_stores, 1);
    let copy = w.tree.join("untracked");
    fs::rename(root, &copy).unwrap();
    assert_eq!(w.facts().nested_path.as_deref(), Some("untracked"));
    fs::remove_file(copy.join("store.json")).unwrap();
    fs::write(copy.join("HEAD"), "ref: refs/heads/main").unwrap();
    fs::create_dir(copy.join("refs")).unwrap();
    assert_eq!(w.facts().nested_path.as_deref(), Some("untracked"));
}

#[test]
fn a_real_store_name_or_a_second_store_inside_a_fixture_stays_protected() {
    let w = World::new();
    commit_fixture(&w, "example");
    commit_fixture(&w, "example/sub");
    assert_eq!(w.facts().nested_path.as_deref(), Some("example/sub"));
    commit_fixture(&w, ".checkpoints");
    assert_eq!(w.facts().nested_path.as_deref(), Some("."));
}

#[test]
fn archive_removal_rechecks_the_original_and_the_verified_copy() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let root = PlatformRootedDir::open(&w.tree).unwrap();
    let folder = PlatformRootedDir::open(&w.base).unwrap();
    let dest = folder.create_private_child_root("archive").unwrap();
    let mut pending = archive::Pending::new(&folder, "archive", &dest);
    let file = w.tree.join("target/release/demo");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut bytes = vec![17; 2 << 20];
    bytes[..20].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x3e\0");
    fs::write(&file, &bytes).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let dir = root
        .open_child_root("target")
        .unwrap()
        .open_child_root("release")
        .unwrap();
    let entry = archive::candidate(
        &dir,
        "demo",
        "target/release/demo",
        &fs::metadata(&file).unwrap(),
    )
    .unwrap();
    let copy = entry.copy(&root, &mut pending).unwrap();
    let zipped = w.base.join("archive").join(&copy.name);
    let valid = fs::read(&zipped).unwrap();
    fs::write(&zipped, "corrupt").unwrap();
    assert!(entry.remove_verified(&root, &dest, &copy).is_err());
    assert!(fs::read(&file).unwrap() == bytes);
    fs::write(&zipped, valid).unwrap();
    bytes[300] ^= 7;
    fs::write(&file, &bytes).unwrap();
    assert!(entry.remove_verified(&root, &dest, &copy).is_err());
    assert!(fs::read(&file).unwrap() == bytes);
    fs::rename(&file, w.base.join("old")).unwrap();
    bytes[300] ^= 7;
    fs::write(&file, &bytes).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(entry.remove_verified(&root, &dest, &copy).is_err());
    assert!(file.exists());
}

#[test]
fn overallocated_incompressible_output_leaves_no_unusable_archive_member() {
    let w = World::new();
    let file = w.output().join("lib.a");
    let mut bytes = vec![0; 1 << 20];
    let mut seed = 123456789u32;
    for chunk in bytes.as_chunks_mut::<4>().0 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        chunk.copy_from_slice(&seed.to_le_bytes());
    }
    bytes[..8].copy_from_slice(b"!<arch>\n");
    fs::write(&file, &bytes).unwrap();
    let mut artifact = inspect_archives(&w.project, &w.tree)
        .unwrap()
        .binaries
        .pop()
        .unwrap();
    // Simulate a linker that reserved extra blocks past EOF.
    artifact.allocated = 2 * artifact.size;
    let root = PlatformRootedDir::open(&w.tree).unwrap();
    let folder = PlatformRootedDir::open(&w.base).unwrap();
    let dest = folder.create_private_child_root("archive").unwrap();
    let mut pending = archive::Pending::new(&folder, "archive", &dest);
    assert!(artifact.copy(&root, &mut pending).is_err());
    assert_eq!(fs::read_dir(w.base.join("archive")).unwrap().count(), 0);
    assert!(fs::read(&file).unwrap() == bytes);
}

#[test]
fn hard_links_sparse_files_and_symlinks_do_not_inflate_output() {
    let w = World::new();
    let root = w.output();
    let copy = root.join("shared");
    fs::write(&copy, [0; 4096]).unwrap();
    fs::hard_link(&copy, root.join("twin")).unwrap();
    fs::hard_link(&copy, w.base.join("outside")).unwrap();
    symlink(&w.base, root.join("link")).unwrap();
    let sparse = root.join("sparse");
    fs::File::create(&sparse).unwrap().set_len(1 << 30).unwrap();
    let f = w.facts();
    assert_eq!(
        f.output_bytes,
        blocks(&root.join("CACHEDIR.TAG")) + blocks(&sparse)
    );
    assert!(f.logical_bytes > 1 << 30);
    assert_eq!(f.shared_bytes, blocks(&copy));
    assert!(!f.nested);
}

#[test]
fn manual_rules_are_distinct_and_empty_local_rules_opt_out() {
    let w = World::new();
    w.output();
    fs::write(w.project.dir.join(IGNORE_FILE), "target/\n").unwrap();
    let f = w.facts();
    assert_eq!(f.excluded[0].source, "project");
    assert_eq!(f.output_bytes, 0);
    assert!(f.custom);
    fs::write(w.tree.join(IGNORE_FILE), "").unwrap();
    let seen = w.facts();
    assert!(seen.excluded.is_empty());
    assert_ne!(f.fingerprint, seen.fingerprint);
    fs::write(w.tree.join(IGNORE_FILE), "tracked\n").unwrap();
    let blocked = w.facts();
    assert_eq!(blocked.excluded[0].source, "tree");
    assert!(!blocked.unknown.is_empty());
}

#[test]
fn branch_evidence_is_local_and_index_changes_are_visible() {
    let w = World::new();
    let first = w.facts();
    assert_eq!(first.merged, Some(true));
    assert_eq!(first.unpushed, Some(1));
    assert!(!first.has_remote_refs);
    fs::write(w.tree.join("tracked"), "draft").unwrap();
    git(&w.tree, &["add", "tracked"]);
    fs::write(w.tree.join("tracked"), "base\n").unwrap();
    let staged = w.facts();
    assert!(staged.staged);
    assert_ne!(staged.fingerprint, first.fingerprint);
    git(&w.tree, &["commit", "-qm", "change"]);
    git(&w.tree, &["remote", "add", "origin", "file:///nonexistent"]);
    git(&w.tree, &["config", "branch.topic.remote", "origin"]);
    git(
        &w.tree,
        &["config", "branch.topic.merge", "refs/heads/topic"],
    );
    assert!(w.facts().upstream_gone);
    git(
        &w.tree,
        &["update-ref", "refs/remotes/origin/topic", "HEAD"],
    );
    let pushed = w.facts();
    assert!(!pushed.upstream_gone);
    assert_eq!(pushed.merged, Some(false));
    assert!(pushed.has_remote_refs);
    assert_eq!(pushed.unpushed, Some(0));
}

#[test]
fn filters_are_not_run_even_when_git_needs_to_compare_content() {
    let w = World::new();
    fs::write(w.tree.join(".gitattributes"), "tracked filter=demo\n").unwrap();
    git(
        &w.tree,
        &["config", "filter.demo.clean", "touch ran-filter && cat"],
    );
    fs::write(w.tree.join("tracked"), "test\n").unwrap();
    let f = w.facts();
    assert!(!w.tree.join("ran-filter").exists());
    assert!(f.unknown.iter().any(|why| why.contains("filter")));
}

#[test]
fn a_nested_repository_or_a_missing_index_cannot_be_selected() {
    let w = World::new();
    let output = w.output();
    git(&output, &["init", "-q", "-b", "main"]);
    assert!(w.facts().nested);
    let admin = worktree::linked(&w.tree).unwrap().unwrap().git_dir;
    fs::write(admin.join("index.lock"), "busy").unwrap();
    assert!(inspect(&w.project, &w.tree).is_err());
    fs::remove_file(admin.join("index.lock")).unwrap();
    fs::remove_file(admin.join("index")).unwrap();
    assert!(inspect(&w.project, &w.tree).is_err());
    assert!(inspect(&w.project, &w.project.dir).is_err());
}

#[test]
fn sparse_index_expansion_preserves_the_staged_answer_and_index() {
    let w = World::new();
    fs::create_dir(w.tree.join("omit")).unwrap();
    fs::write(w.tree.join("omit/hidden"), "hidden\n").unwrap();
    git(&w.tree, &["add", "."]);
    git(&w.tree, &["commit", "-qm", "a directory outside the cone"]);
    git(&w.tree, &["config", "advice.sparseIndexExpanded", "true"]);
    git(
        &w.tree,
        &["sparse-checkout", "set", "--sparse-index", "keep"],
    );
    assert!(!w.tree.join("omit").exists());
    let admin = worktree::linked(&w.tree).unwrap().unwrap().git_dir;
    let check = |draft| {
        // A recycle resets config.worktree before its last look at the old index.
        // Git expands the index in memory and can print performance advice.
        git(
            &w.tree,
            &["config", "--worktree", "core.sparseCheckout", "false"],
        );
        let before = fs::read(admin.join("index")).unwrap();
        assert_eq!(crate::git::staged(&w.tree, ".git"), Ok(draft));
        assert_eq!(crate::git::staged(&admin, "."), Ok(draft));
        let facts = w.facts();
        assert_eq!(facts.staged, draft);
        assert!(facts
            .unknown
            .iter()
            .any(|msg| msg.contains("hides changes")));
        assert_eq!(fs::read(admin.join("index")).unwrap(), before);
    };
    check(false);
    git(
        &w.tree,
        &["config", "--worktree", "core.sparseCheckout", "true"],
    );
    fs::write(w.tree.join("tracked"), "staged draft\n").unwrap();
    git(&w.tree, &["add", "tracked"]);
    fs::write(w.tree.join("tracked"), "base\n").unwrap();
    check(true);
}
