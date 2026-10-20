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
        let _ = fs::remove_dir_all(&self.0);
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
    // entries are identical to `walk_tree`'s, `.jj` included.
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
    assert!(paths(&capture).contains(&".jj/store"));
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
