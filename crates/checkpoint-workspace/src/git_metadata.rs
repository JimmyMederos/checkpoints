//! Optional provenance metadata, never a cleanliness or deletion decision.
//!
//! Unsupported layouts, budgets, unborn HEAD and malformed data all omit the
//! annotation. There is no subprocess fallback and no claim of a snapshot of
//! Git state contemporaneous with the independently captured working files.
use std::path::Path;
use std::time::Duration;

use checkpoint_fs::PlatformRootedDir;
use checkpoint_gitread::{GitRepo, Limits};

pub(crate) fn head(tree: &Path) -> Option<String> {
    head_with(tree, false)
}

/// [`head`] in a repository that may borrow objects through
/// `objects/info/alternates` (as `ws new` reads it; HEAD itself is never
/// read from a borrowed store).
pub(crate) fn head_following_alternates(tree: &Path) -> Option<String> {
    head_with(tree, true)
}

fn head_with(tree: &Path, follow_alternates: bool) -> Option<String> {
    let root = PlatformRootedDir::open(tree).ok()?;
    let limits = Limits {
        time: Duration::from_millis(250),
        memory: 8 * 1024 * 1024,
        ..Limits::default()
    };
    let repo = if follow_alternates {
        GitRepo::open_following_alternates(&root, limits)
    } else {
        GitRepo::open(&root, limits)
    }
    .ok()?;
    repo.head().ok()?.oid.map(|oid| oid.to_hex())
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            std::fs::create_dir_all(std::env::temp_dir()).unwrap();
            let path = std::env::temp_dir().join(format!(
                "checkpoint-head-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            for relative in [".git", ".git/objects", ".git/refs", ".git/refs/heads"] {
                std::fs::create_dir(path.join(relative)).unwrap();
            }
            std::fs::write(
                path.join(".git/config"),
                "[core]\nrepositoryformatversion = 0\n",
            )
            .unwrap();
            Self(path)
        }
        fn write(&self, relative: &str, data: &str) {
            std::fs::write(self.0.join(relative), data).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.0);
        }
    }

    #[test]
    fn informational_head_handles_unborn_attached_packed_and_detached_refs() {
        let f = Fixture::new();
        let id = "1234567890123456789012345678901234567890";
        f.write(".git/HEAD", "ref: refs/heads/main\n");
        assert_eq!(head(&f.0), None);
        f.write(".git/refs/heads/main", &format!("{id}\n"));
        assert_eq!(head(&f.0).as_deref(), Some(id));
        std::fs::remove_file(f.0.join(".git/refs/heads/main")).unwrap();
        f.write(
            ".git/packed-refs",
            &format!("# pack-refs with: peeled fully-peeled sorted\n{id} refs/heads/main\n"),
        );
        assert_eq!(head(&f.0).as_deref(), Some(id));
        f.write(".git/HEAD", &format!("{id}\n"));
        assert_eq!(head(&f.0).as_deref(), Some(id));
    }

    #[test]
    fn malformed_or_unsupported_repository_omits_annotation_without_fallback() {
        let f = Fixture::new();
        f.write(".git/HEAD", "not a valid ref\n");
        assert_eq!(head(&f.0), None);
        f.write(".git/HEAD", "1234567890123456789012345678901234567890\n");
        f.write(".git/config", "[core]\nrepositoryformatversion = 99\n");
        assert_eq!(head(&f.0), None);
    }

    #[cfg(unix)]
    #[test]
    fn redirected_head_is_not_followed() {
        let f = Fixture::new();
        f.write("outside", "1234567890123456789012345678901234567890\n");
        std::os::unix::fs::symlink("../outside", f.0.join(".git/HEAD")).unwrap();
        assert_eq!(head(&f.0), None);
    }
}
