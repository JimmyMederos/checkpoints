#[path = "support/source_scan.rs"]
mod source_scan;

use source_scan::{forbidden_tokens, rust_sources};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        for _ in 0..16 {
            std::fs::create_dir_all(std::env::temp_dir()).unwrap();
            let path = std::env::temp_dir().join(format!(
                "ckpt-source-scan-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create exclusive scratch: {error}"),
            }
        }
        panic!("exclusive scratch names collided repeatedly");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        checkpoint_testdir::remove_tree(&self.0).expect("remove only owned source-scan scratch");
    }
}

#[test]
fn nested_rust_sources_are_enumerated_and_forbidden_tokens_are_detected() {
    let scratch = Scratch::new();
    let root = scratch.path();
    std::fs::create_dir_all(root.join("odb/deeper")).unwrap();
    std::fs::write(root.join("lib.rs"), "mod odb;\n").unwrap();
    std::fs::write(root.join("odb/loose.rs"), "fn harmless() {}\n").unwrap();
    std::fs::write(
        root.join("odb/deeper/forbidden.rs"),
        "fn forbidden() { std::env::var(\"GIT_DIR\"); Command::new(\"git\"); }\n",
    )
    .unwrap();
    std::fs::write(root.join("ignored.txt"), "std::env Command::new").unwrap();
    let sources = rust_sources(root).unwrap();
    let paths: Vec<_> = sources
        .iter()
        .map(|(path, _)| path.strip_prefix(root).unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            std::path::Path::new("lib.rs"),
            std::path::Path::new("odb/deeper/forbidden.rs"),
            std::path::Path::new("odb/loose.rs")
        ]
    );
    for (banned, comments) in [
        (&["std::env", "env::var"][..], false),
        (&["Command::new"][..], true),
    ] {
        let hits = forbidden_tokens(root, banned, comments).unwrap();
        assert_eq!(hits.len(), banned.len());
        assert!(hits.iter().all(|hit| hit.contains("forbidden.rs:1:")));
    }
}

#[test]
fn enumeration_and_reads_fail_closed_instead_of_omitting_sources() {
    let scratch = Scratch::new();
    let root = scratch.path();
    assert!(
        rust_sources(root).is_err(),
        "empty trees must not pass vacuously"
    );
    assert!(rust_sources(&root.join("absent")).is_err());
    std::fs::write(root.join("lib.rs"), "fn harmless() {}\n").unwrap();
    std::fs::create_dir(root.join("nested")).unwrap();
    std::fs::write(root.join("nested/unreadable.rs"), [0xff, 0xfe]).unwrap();
    assert_eq!(
        rust_sources(root).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert!(forbidden_tokens(root, &["std::env"], false).is_err());
}

#[cfg(unix)]
#[test]
fn linked_source_entries_refuse_instead_of_skipping_a_subtree() {
    let scratch = Scratch::new();
    let root = scratch.path();
    std::fs::write(root.join("lib.rs"), "fn harmless() {}\n").unwrap();
    std::os::unix::fs::symlink("missing", root.join("nested")).unwrap();
    assert_eq!(
        rust_sources(root).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
}
