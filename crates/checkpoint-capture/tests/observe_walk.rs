//! The observing walk (`observe_tree`): the capture walk's rules, kept, with
//! what a capture refuses on reported instead, and what it prunes named.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::{
    observe_tree, walk_tree, Boundary, IgnoreSet, ObserveOptions, WalkBudgets,
};
use checkpoint_fs::{EntryKind, PlatformRootedDir};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-observe-walk-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Restore any directory a test made unreadable so cleanup works.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.0.join("locked"), fs::Permissions::from_mode(0o755));
        }
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn ignore(patterns: &[&str]) -> IgnoreSet {
    IgnoreSet::explicit(
        Some(".ckptignore".to_string()),
        patterns.iter().map(|p| p.to_string()).collect(),
    )
}

fn paths(walk: &checkpoint_capture::WalkOutput) -> Vec<&str> {
    walk.entries.iter().map(|e| e.path.as_str()).collect()
}

#[test]
fn it_sees_what_a_capture_sees_and_names_what_is_pruned() {
    let temp = TempDir::new("pruned");
    let root = temp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("target/debug")).unwrap();
    fs::create_dir_all(root.join("web/node_modules/x")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".jj")).unwrap();
    fs::write(root.join("src/lib.rs"), b"a").unwrap();
    fs::write(root.join("target/debug/app"), b"bin").unwrap();
    fs::write(root.join("web/node_modules/x/i.js"), b"js").unwrap();
    fs::write(root.join("web/app.js"), b"app").unwrap();
    fs::write(root.join(".git/HEAD"), b"ref").unwrap();
    fs::write(root.join(".jj/store"), b"s").unwrap();
    let rooted = PlatformRootedDir::open(root).unwrap();
    let boundary = Boundary::new(root);
    let set = ignore(&["target/", "node_modules/"]);

    let observed = observe_tree(
        &rooted,
        &boundary,
        &set,
        WalkBudgets::default(),
        ObserveOptions {
            extra_protected_names: &[".jj", ".sl"],
        },
    )
    .unwrap();

    assert_eq!(paths(&observed.walk), ["src/lib.rs", "web/app.js"]);
    let mut ignored: Vec<(&str, EntryKind)> = observed
        .ignored
        .iter()
        .map(|row| (row.path.as_str(), row.kind))
        .collect();
    ignored.sort_by_key(|row| row.0);
    assert_eq!(
        ignored,
        [
            ("target", EntryKind::Dir),
            ("web/node_modules", EntryKind::Dir)
        ]
    );
    let mut protected = observed.protected.clone();
    protected.sort();
    assert_eq!(protected, [".git", ".jj"]);
    assert!(observed.unreadable.is_empty());

    // The same rules as the capture walk: with no extra names, the walk
    // entries are identical to `walk_tree`'s, and `.jj` is protected like
    // `.git` either way.
    let plain = observe_tree(
        &rooted,
        &boundary,
        &set,
        WalkBudgets::default(),
        ObserveOptions::default(),
    )
    .unwrap();
    let capture = walk_tree(&rooted, &boundary, &set, WalkBudgets::default()).unwrap();
    assert_eq!(plain.walk.entries, capture.entries);
    assert!(!paths(&capture).contains(&".jj/store"));
    let mut plain_protected = plain.protected.clone();
    plain_protected.sort();
    assert_eq!(plain_protected, [".git", ".jj"]);
}

#[test]
fn other_vcs_metadata_is_protected_at_any_depth_like_git() {
    let temp = TempDir::new("vcs-meta");
    let root = temp.path();
    for dir in [
        ".jj/repo",
        ".sl/store",
        "pkg/.git",
        "pkg/.jj",
        "pkg/deep/.sl",
        "pkg/src",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for file in [
        ".jj/repo/op",
        ".sl/store/x",
        "pkg/.git/HEAD",
        "pkg/.jj/y",
        "pkg/deep/.sl/z",
        "pkg/src/lib.rs",
        "keep.txt",
    ] {
        fs::write(root.join(file), b"x").unwrap();
    }
    let rooted = PlatformRootedDir::open(root).unwrap();
    let boundary = Boundary::new(root);
    // A user negation cannot pull them back in either.
    let set = ignore(&["!.jj/repo/op", "!.sl/store/x"]);
    let walk = walk_tree(&rooted, &boundary, &set, WalkBudgets::default()).unwrap();
    assert_eq!(paths(&walk), ["keep.txt", "pkg/src/lib.rs"]);
    assert_eq!(
        checkpoint_capture::walk::protected_boundary(&boundary, "pkg/deep/.sl/z"),
        Some(".sl")
    );
    assert_eq!(
        checkpoint_capture::walk::protected_boundary(&boundary, ".jj/repo/op"),
        Some(".jj")
    );
}

/// A tree wide enough to cross every batching threshold of the walk: a
/// directory past one stat batch, many directories holding a few files each,
/// a link and nesting. The result must be exactly the entries that exist, in
/// order, whatever the batching did.
#[test]
fn batched_stats_see_every_file_exactly_once_in_order() {
    let temp = TempDir::new("batches");
    let root = temp.path();
    let mut expected: Vec<String> = Vec::new();
    fs::create_dir_all(root.join("flat")).unwrap();
    for i in 0..2600 {
        let rel = format!("flat/f{i:05}");
        fs::write(root.join(&rel), format!("{i}")).unwrap();
        expected.push(rel);
    }
    for d in 0..150 {
        let dir = format!("many/d{d:03}/sub");
        fs::create_dir_all(root.join(&dir)).unwrap();
        for f in 0..3 {
            let rel = format!("{dir}/g{f}");
            fs::write(root.join(&rel), b"g").unwrap();
            expected.push(rel);
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("flat/f00000", root.join("link")).unwrap();
        expected.push("link".to_string());
    }
    expected.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a, b));
    let rooted = PlatformRootedDir::open(root).unwrap();
    let walk = walk_tree(
        &rooted,
        &Boundary::new(root),
        &IgnoreSet::none(),
        WalkBudgets::default(),
    )
    .unwrap();
    let got: Vec<String> = walk.entries.iter().map(|e| e.path.clone()).collect();
    assert_eq!(got, expected);
}

/// On Linux the walk's own stat IS the stat-cache stamp: the tuple a path
/// probe reads, field for field, so a historical row can be recorded without a
/// second stat. Links carry none.
#[cfg(target_os = "linux")]
#[test]
fn the_walks_stat_is_the_probe_stamp() {
    let temp = TempDir::new("stamps");
    let root = temp.path();
    fs::create_dir_all(root.join("a/b")).unwrap();
    fs::write(root.join("a/b/f.txt"), b"hello").unwrap();
    fs::write(root.join("top"), b"").unwrap();
    std::os::unix::fs::symlink("top", root.join("ln")).unwrap();
    let rooted = PlatformRootedDir::open(root).unwrap();
    let walk = walk_tree(
        &rooted,
        &Boundary::new(root),
        &IgnoreSet::none(),
        WalkBudgets::default(),
    )
    .unwrap();
    assert_eq!(paths(&walk), ["a/b/f.txt", "ln", "top"]);
    for entry in &walk.entries {
        match &entry.kind {
            checkpoint_capture::WalkEntryKind::File { size, .. } => {
                let walked = entry.stamp.expect("a rooted lstat yields a stamp on Linux");
                assert_eq!(walked.size(), *size);
                let probed = checkpoint_capture::stat_cache::probe_stamp(root, &entry.path);
                assert_eq!(Some(walked), probed, "{}", entry.path);
            }
            checkpoint_capture::WalkEntryKind::Link { .. } => assert!(entry.stamp.is_none()),
        }
    }
}

#[test]
fn the_default_walk_budget_admits_monorepo_sized_trees() {
    let budgets = WalkBudgets::default();
    assert!(budgets.max_entries >= 4_000_000);
    assert_eq!(budgets.max_depth, 512);
}

#[test]
fn links_are_recorded_as_links_and_never_followed() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = TempDir::new("outside");
        fs::write(outside.path().join("secret.txt"), b"s").unwrap();
        let temp = TempDir::new("links");
        let root = temp.path();
        symlink(outside.path(), root.join("escape")).unwrap();
        symlink("missing", root.join("dangling")).unwrap();
        symlink(".", root.join("loop")).unwrap();
        fs::create_dir(root.join("target")).unwrap();
        symlink(outside.path(), root.join("target/escape")).unwrap();
        let rooted = PlatformRootedDir::open(root).unwrap();
        let observed = observe_tree(
            &rooted,
            &Boundary::new(root),
            &ignore(&["target/"]),
            WalkBudgets::default(),
            ObserveOptions::default(),
        )
        .unwrap();
        assert_eq!(paths(&observed.walk), ["dangling", "escape", "loop"]);
        assert!(observed
            .walk
            .entries
            .iter()
            .all(|e| matches!(e.kind, checkpoint_capture::WalkEntryKind::Link { .. })));
        assert!(observed.unreadable.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_directory_is_reported_and_the_rest_is_still_walked() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new("locked");
    let root = temp.path();
    fs::create_dir(root.join("locked")).unwrap();
    fs::write(root.join("locked/inside.txt"), b"x").unwrap();
    fs::write(root.join("ok.txt"), b"x").unwrap();
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(root.join("locked")).is_ok() {
        // Running with privileges that ignore permission bits (root).
        return;
    }
    let rooted = PlatformRootedDir::open(root).unwrap();
    let boundary = Boundary::new(root);

    // A capture refuses the whole tree...
    let refused = walk_tree(
        &rooted,
        &boundary,
        &IgnoreSet::none(),
        WalkBudgets::default(),
    )
    .unwrap_err();
    assert_eq!(refused.code, "files/unreadable-directory");

    // ...an observation names the path and keeps looking.
    let observed = observe_tree(
        &rooted,
        &boundary,
        &IgnoreSet::none(),
        WalkBudgets::default(),
        ObserveOptions::default(),
    )
    .unwrap();
    assert_eq!(paths(&observed.walk), ["ok.txt"]);
    assert_eq!(observed.unreadable.len(), 1);
    assert_eq!(observed.unreadable[0].path, "locked");
    assert_eq!(observed.unreadable[0].code, "EACCES");
}

#[test]
fn a_budget_breach_still_refuses_because_totals_would_be_short() {
    let temp = TempDir::new("budget");
    let root = temp.path();
    for name in ["a", "b", "c"] {
        fs::write(root.join(name), b"x").unwrap();
    }
    let rooted = PlatformRootedDir::open(root).unwrap();
    let err = observe_tree(
        &rooted,
        &Boundary::new(root),
        &IgnoreSet::none(),
        WalkBudgets {
            max_depth: 8,
            max_entries: 2,
        },
        ObserveOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err.code, "files/walk-budget-exceeded");
}

#[test]
fn the_workspace_marker_is_protected_at_the_root_only() {
    let temp = TempDir::new("ws-marker");
    let root = temp.path();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join(".checkpoint-workspace"), b"m").unwrap();
    fs::write(root.join("sub/.checkpoint-workspace"), b"data").unwrap();
    fs::write(root.join("keep.txt"), b"k").unwrap();
    let rooted = PlatformRootedDir::open(root).unwrap();
    let boundary = Boundary::new(root);
    // A negation cannot pull the root marker back in.
    let set = ignore(&["!.checkpoint-workspace"]);
    let walk = walk_tree(&rooted, &boundary, &set, WalkBudgets::default()).unwrap();
    assert_eq!(paths(&walk), ["keep.txt", "sub/.checkpoint-workspace"]);
    let observed = observe_tree(
        &rooted,
        &boundary,
        &set,
        WalkBudgets::default(),
        ObserveOptions::default(),
    )
    .unwrap();
    assert_eq!(observed.protected, [".checkpoint-workspace"]);
}
