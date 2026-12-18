//! `workspace_status` against real directories: the classes, the protected
//! metadata, links, unreadable paths and git, each as the filesystem and the
//! `git` executable actually behave. Tests that need git skip when it is not
//! installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_workspace::{workspace_status, Saved, Vcs};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-ws-status-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, body: &[u8]) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.0.join("locked"), fs::Permissions::from_mode(0o755));
        }
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// The store lives beside the project, so it is never part of it.
fn status_of(temp: &TempDir) -> checkpoint_workspace::WorkspaceStatus {
    workspace_status(temp.path(), &temp.path().join(".checkpoints")).unwrap()
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn everything_is_project_data_unless_ckptignore_names_it() {
    let temp = TempDir::new("classes");
    temp.write("src/lib.rs", b"12345");
    temp.write("docs/internal/plan.md", b"plan");
    temp.write(".env", b"SECRET=1");
    temp.write("target/debug/app", b"0123456789");
    temp.write("target/debug/deps/x", b"01");
    temp.write("web/node_modules/dep/index.js", b"js");
    let policy_file: &[u8] = b"# build output\ntarget/\nnode_modules/\n";
    temp.write(".ckptignore", policy_file);

    let status = status_of(&temp);
    let class = &status.classification;
    // src/lib.rs (5) + plan.md (4) + .env (8) + the .ckptignore itself.
    assert_eq!(class.project_data.files, 4);
    assert_eq!(
        class.project_data.bytes,
        5 + 4 + 8 + policy_file.len() as u64
    );
    assert_eq!(class.vcs_tracked.files, 0);
    assert_eq!(class.ignored.files, 3);
    assert_eq!(class.ignored.bytes, 10 + 2 + 2);
    let roots: Vec<(&str, u64)> = class
        .ignored_roots
        .iter()
        .map(|r| (r.path.as_str(), r.bytes))
        .collect();
    assert_eq!(roots, [("target", 12), ("web/node_modules", 2)]);
    assert!(!status.is_cannot_tell());
    assert_eq!(status.saved, Saved::NoStore);
}

#[test]
fn with_no_ignore_file_nothing_is_ignored() {
    let temp = TempDir::new("no-ignore");
    temp.write("target/debug/app", b"0123456789");
    temp.write("src/a.rs", b"a");
    let status = status_of(&temp);
    assert_eq!(status.classification.ignored.files, 0);
    assert_eq!(status.classification.project_data.files, 2);
}

#[test]
fn protected_metadata_is_reported_apart_and_never_counted() {
    let temp = TempDir::new("protected");
    temp.write("src/a.rs", b"a");
    temp.write(".git/HEAD", b"ref: refs/heads/main\n");
    temp.write(".jj/repo/store", b"jj");
    temp.write(".sl/store", b"sl");
    temp.write("vendor/dep/.git/config", b"nested");
    temp.write(".checkpoints/store.json", b"{}");
    // An ignore line cannot turn protected metadata into anything else.
    temp.write(".ckptignore", b".git/\n");

    let status = status_of(&temp);
    let class = &status.classification;
    assert_eq!(class.project_data.files, 2); // src/a.rs and .ckptignore
    assert_eq!(class.ignored.files, 0);
    assert_eq!(
        status.protected,
        [".checkpoints", ".git", ".jj", ".sl", "vendor/dep/.git"]
    );
}

#[cfg(unix)]
#[test]
fn links_are_never_followed_in_the_tree_or_beneath_ignored_directories() {
    use std::os::unix::fs::symlink;
    let outside = TempDir::new("outside");
    outside.write("big.bin", &vec![0_u8; 4096]);
    outside.write("deep/more.bin", &vec![0_u8; 4096]);

    let temp = TempDir::new("links");
    temp.write("a.txt", b"a");
    symlink(outside.path(), temp.path().join("escape")).unwrap();
    symlink("nowhere", temp.path().join("dangling")).unwrap();
    symlink(".", temp.path().join("loop")).unwrap();
    temp.write("target/real", b"01234");
    symlink(outside.path(), temp.path().join("target/escape")).unwrap();
    symlink(outside.path(), temp.path().join("target/loop")).unwrap();
    temp.write(".ckptignore", b"target/\n");

    let status = status_of(&temp);
    let class = &status.classification;
    // a.txt, .ckptignore and three links; the links weigh nothing.
    assert_eq!(class.project_data.files, 5);
    assert_eq!(class.project_data.bytes, 1 + 8);
    // target/real plus two links, none followed.
    assert_eq!(class.ignored.files, 3);
    assert_eq!(class.ignored.bytes, 5);
    assert!(!status.is_cannot_tell());
}

#[cfg(unix)]
#[test]
fn an_unreadable_directory_makes_the_verdict_cannot_tell_and_names_it() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new("unreadable");
    temp.write("ok.txt", b"ok");
    temp.write("locked/inside.txt", b"x");
    fs::set_permissions(
        temp.path().join("locked"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    if fs::read_dir(temp.path().join("locked")).is_ok() {
        return; // privileges that ignore permission bits (root)
    }
    let status = status_of(&temp);
    assert!(status.is_cannot_tell());
    let named: Vec<(&str, &str)> = status
        .classification
        .cannot_tell
        .iter()
        .map(|row| (row.path.as_str(), row.code.as_str()))
        .collect();
    assert_eq!(named, [("locked", "EACCES")]);
    // What was readable is still counted, and nothing silently vanished.
    assert_eq!(status.classification.project_data.files, 1);
    let json = checkpoint_format::canonicalize(&status.to_json()).unwrap();
    assert!(json.contains("\"verdict\":\"cannot_tell\""), "{json}");
}

#[cfg(unix)]
#[test]
fn an_unreadable_directory_inside_an_ignored_one_is_named_too() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new("ignored-unreadable");
    temp.write("src/a.rs", b"a");
    temp.write("target/ok", b"12");
    temp.write("target/locked/inside", b"x");
    temp.write(".ckptignore", b"target/\n");
    let locked = temp.path().join("target/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = fs::read_dir(&locked).is_err();
    let status = status_of(&temp);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if !unreadable {
        return;
    }
    assert!(status.is_cannot_tell());
    assert_eq!(status.classification.cannot_tell[0].path, "target/locked");
}

#[test]
fn a_missing_root_is_a_typed_refusal_not_an_empty_tree() {
    let temp = TempDir::new("missing");
    let err = workspace_status(&temp.path().join("nope"), &temp.path().join("store")).unwrap_err();
    assert!(!err.code.is_empty());
}

#[test]
fn git_facts_that_cannot_be_obtained_are_unknown_never_guessed() {
    // Whether git is missing or merely refuses this directory, the answer
    // is `Unknown`, never `None` ("not a repository") or invented facts.
    let missing = std::env::temp_dir().join("ckpt-ws-status-does-not-exist-anywhere");
    let vcs = checkpoint_workspace::git::probe(&missing, &|_| false);
    assert!(matches!(vcs, Vcs::Unknown { .. }), "{vcs:?}");
}

#[test]
fn a_directory_that_is_not_a_repository_says_none() {
    if !git_available() {
        return;
    }
    let temp = TempDir::new("not-a-repo");
    temp.write("a.txt", b"a");
    // Guard against an ancestor repository (a checkout under /tmp).
    let probe = checkpoint_workspace::git::probe(temp.path(), &|_| false);
    match probe {
        Vcs::None => {}
        Vcs::Git(_) => {} // the temp dir sits inside someone's repository
        Vcs::Unknown { reason } => panic!("git is installed but facts were unknown: {reason}"),
    }
}

#[test]
fn clean_tracked_modified_tracked_untracked_and_ignored_are_told_apart() {
    if !git_available() {
        return;
    }
    let temp = TempDir::new("git-classes");
    git(temp.path(), &["init", "-q"]);
    temp.write("clean.rs", b"fn main() {}\n");
    temp.write("edited.rs", b"old\n");
    temp.write("target/out.o", b"0123456789");
    temp.write(".gitignore", b"target/\n.env\n");
    git(temp.path(), &["add", "-A"]);
    git(temp.path(), &["commit", "-q", "-m", "one"]);
    temp.write("edited.rs", b"new, and longer\n");
    temp.write("notes/plan.md", b"internal");
    temp.write(".env", b"SECRET=1\n");
    temp.write(".ckptignore", b"target/\n");

    let status = status_of(&temp);
    let Vcs::Git(facts) = &status.vcs else {
        panic!("expected git facts, got {:?}", status.vcs);
    };
    assert_eq!(facts.branch.as_deref(), Some("main"));
    assert!(!facts.detached);
    assert_eq!(facts.head.as_ref().map(String::len), Some(40));
    assert_eq!(facts.modified, 1);
    assert_eq!(facts.in_progress, None);
    // Never pushed anywhere: the one commit is unpushed.
    assert_eq!(facts.unpushed, Some(1));

    let class = &status.classification;
    // clean.rs and .gitignore are committed and unmodified.
    assert_eq!(class.vcs_tracked.files, 2);
    // edited.rs (modified), notes/plan.md (untracked), .env (gitignored but
    // NOT ckptignored, so project data), .ckptignore (untracked).
    assert_eq!(class.project_data.files, 4);
    assert_eq!(class.ignored.files, 1);
    assert_eq!(class.ignored.bytes, 10);
    assert_eq!(
        status.protected,
        [".git"],
        "git's own directory is protected, not project data"
    );
}

#[test]
fn an_unborn_repository_has_nothing_safe_in_it() {
    if !git_available() {
        return;
    }
    let temp = TempDir::new("git-unborn");
    git(temp.path(), &["init", "-q"]);
    temp.write("staged.rs", b"x");
    git(temp.path(), &["add", "staged.rs"]);
    let status = status_of(&temp);
    let Vcs::Git(facts) = &status.vcs else {
        panic!("expected git facts, got {:?}", status.vcs);
    };
    assert_eq!(facts.head, None);
    assert_eq!(facts.unpushed, Some(0));
    // Staged is not committed: no commit holds the file, so it is data.
    assert_eq!(status.classification.vcs_tracked.files, 0);
    assert_eq!(status.classification.project_data.files, 1);
}

#[test]
fn unpushed_commits_and_a_merge_in_progress_are_reported() {
    if !git_available() {
        return;
    }
    let temp = TempDir::new("git-remote");
    let remote = TempDir::new("git-remote-bare");
    git(remote.path(), &["init", "-q", "--bare"]);
    git(temp.path(), &["init", "-q"]);
    temp.write("a.txt", b"base\n");
    git(temp.path(), &["add", "-A"]);
    git(temp.path(), &["commit", "-q", "-m", "base"]);
    git(
        temp.path(),
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    git(temp.path(), &["push", "-q", "origin", "main"]);
    temp.write("a.txt", b"local\n");
    git(temp.path(), &["commit", "-q", "-am", "local one"]);
    temp.write("b.txt", b"b\n");
    git(temp.path(), &["add", "-A"]);
    git(temp.path(), &["commit", "-q", "-m", "local two"]);

    let status = status_of(&temp);
    let Vcs::Git(facts) = &status.vcs else {
        panic!("expected git facts");
    };
    assert_eq!(facts.unpushed, Some(2));

    // A conflicting merge leaves MERGE_HEAD behind.
    git(temp.path(), &["checkout", "-q", "-b", "other", "HEAD~2"]);
    temp.write("a.txt", b"other\n");
    git(temp.path(), &["commit", "-q", "-am", "other"]);
    let merge = Command::new("git")
        .arg("-C")
        .arg(temp.path())
        .args(["-c", "user.name=T", "-c", "user.email=t@e.invalid"])
        .args(["merge", "main"])
        .output()
        .unwrap();
    assert!(!merge.status.success(), "the merge must conflict");
    let status = status_of(&temp);
    let Vcs::Git(facts) = &status.vcs else {
        panic!("expected git facts");
    };
    assert_eq!(facts.in_progress, Some("merge"));
    assert!(facts.modified >= 1);
}

#[test]
fn a_project_below_the_repository_top_is_classified_by_its_own_paths() {
    if !git_available() {
        return;
    }
    let temp = TempDir::new("git-subdir");
    git(temp.path(), &["init", "-q"]);
    temp.write("proj/kept.rs", b"kept");
    temp.write("proj/edited.rs", b"old");
    temp.write("elsewhere/other.rs", b"other");
    git(temp.path(), &["add", "-A"]);
    git(temp.path(), &["commit", "-q", "-m", "one"]);
    temp.write("proj/edited.rs", b"newer");
    temp.write("elsewhere/other.rs", b"changed elsewhere");

    let root = temp.path().join("proj");
    let status = workspace_status(&root, &root.join(".checkpoints")).unwrap();
    let class = &status.classification;
    assert_eq!(class.vcs_tracked.files, 1, "{class:?}");
    assert_eq!(class.project_data.files, 1);
    let Vcs::Git(facts) = &status.vcs else {
        panic!("expected git facts");
    };
    assert_eq!(
        fs::canonicalize(&facts.toplevel).unwrap(),
        fs::canonicalize(temp.path()).unwrap()
    );
}

#[test]
fn protected_metadata_beneath_an_ignored_directory_is_found_and_listed() {
    let temp = TempDir::new("ignored-metadata");
    temp.write(".ckptignore", b"third_party/\n");
    temp.write("src/lib.rs", b"1");
    // The walk prunes `third_party/` without listing it; the measuring pass
    // looks at every name it counts.
    temp.write("third_party/lib/.git/HEAD", b"ref: refs/heads/main\n");
    temp.write("third_party/other/.jj/repo", b"x");
    temp.write("third_party/deep/er/.sl/store", b"x");
    temp.write("third_party/plain/readme.md", b"x");
    temp.write("third_party/inner/.checkpoint-workspace", b"{}");
    // A store: store.json beside heads/, records/ and objects/.
    temp.write("third_party/kept/store.json", b"{}");
    for sub in ["heads", "records", "objects"] {
        fs::create_dir_all(temp.path().join("third_party/kept").join(sub)).unwrap();
    }
    let status = status_of(&temp);
    assert_eq!(
        status.protected_in_ignored,
        [
            "third_party/deep/er/.sl",
            "third_party/inner/.checkpoint-workspace",
            "third_party/kept",
            "third_party/lib/.git",
            "third_party/other/.jj",
        ]
    );
    // Also in the general protected list, and none of it is project data.
    for path in &status.protected_in_ignored {
        assert!(status.protected.contains(path), "{path}");
    }
    assert_eq!(status.classification.project_data.files, 2);
}
