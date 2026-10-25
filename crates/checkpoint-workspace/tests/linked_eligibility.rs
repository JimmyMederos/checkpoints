#![cfg(all(feature = "native-linked-eligibility", target_os = "linux"))]

//! Five of the six fixed primary actual-consumer fixtures, plus separately
//! named mode/REUC/recheck policy controls. The real-finalization collision
//! fixture is pending a reviewed derivative; this unchanged reader has no
//! injection hook. No manufactured provider error substitutes for that case.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use checkpoint_fs::PlatformRootedDir;
use checkpoint_gitread::{GitRepo, Limits, Reason};
use checkpoint_workspace::linked_eligibility::{
    assess_linked, recheck_linked, LinkedAssessment, LinkedDecision, LinkedEnrollment,
};

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let output = command
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "credential.helper=",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .expect("trusted fixture Git must be installed");
    assert!(
        output.status.success(),
        "fixture Git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

struct Fixture {
    base: PathBuf,
    main: PathBuf,
    lane: PathBuf,
    tree: PlatformRootedDir,
    enrollment: LinkedEnrollment,
}

impl Fixture {
    fn new(gitlink: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-native-linked-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&base).unwrap();
        let main = base.join("main");
        let lane = base.join("lane");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-b", "main"]);
        git(&main, &["config", "user.name", "Fixture"]);
        git(&main, &["config", "user.email", "fixture@example.invalid"]);
        fs::create_dir(main.join("src")).unwrap();
        fs::write(main.join("src/app.txt"), b"committed\n").unwrap();
        fs::set_permissions(main.join("src/app.txt"), fs::Permissions::from_mode(0o644)).unwrap();
        git(&main, &["add", "src/app.txt"]);
        git(&main, &["commit", "-m", "baseline"]);
        if gitlink {
            let head = String::from_utf8(git(&main, &["rev-parse", "HEAD"])).unwrap();
            let row = format!("160000,{},submodule", head.trim());
            git(&main, &["update-index", "--add", "--cacheinfo", &row]);
            git(&main, &["commit", "-m", "gitlink fixture"]);
        }
        git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "agent",
                lane.to_str().unwrap(),
                "HEAD",
            ],
        );
        fs::write(lane.join("src/app.txt"), b"unstaged draft\n").unwrap();
        fs::set_permissions(lane.join("src/app.txt"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::create_dir(lane.join("internal")).unwrap();
        fs::write(lane.join("internal/notes.txt"), b"not tracked by Git\n").unwrap();
        fs::set_permissions(
            lane.join("internal/notes.txt"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let tree = PlatformRootedDir::open(&lane).unwrap();
        let repo = GitRepo::open(&tree, Limits::default()).unwrap();
        let location = repo.location();
        let enrollment = LinkedEnrollment {
            work_tree_path: lane.clone(),
            work_tree: tree.identity(),
            git_dir: location.git_dir,
            common_dir: location.common_dir,
        };
        Self {
            base,
            main,
            lane,
            tree,
            enrollment,
        }
    }

    fn assess(&self, limits: Limits) -> LinkedAssessment {
        assess_linked(&self.tree, &self.enrollment, limits, true)
    }

    fn inventory(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        fn visit(root: &Path, current: &Path, result: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
            for entry in fs::read_dir(current).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                assert!(!kind.is_symlink());
                if kind.is_dir() {
                    visit(root, &entry.path(), result);
                } else {
                    assert!(kind.is_file());
                    result.insert(
                        entry.path().strip_prefix(root).unwrap().to_path_buf(),
                        (
                            entry.metadata().unwrap().permissions().mode(),
                            fs::read(entry.path()).unwrap(),
                        ),
                    );
                }
            }
        }
        let mut result = BTreeMap::new();
        visit(&self.base, &self.base, &mut result);
        result
    }

    fn git_dir(&self) -> PathBuf {
        PathBuf::from(
            GitRepo::open(&self.tree, Limits::default())
                .unwrap()
                .location()
                .git_dir_text
                .clone(),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("retained failing linked fixture: {}", self.base.display());
        } else {
            fs::remove_dir_all(&self.base).unwrap();
        }
    }
}

fn code(result: &LinkedAssessment, expected: &str) -> bool {
    result
        .blockers()
        .iter()
        .any(|blocker| blocker.code == expected)
}

#[test]
fn primary_ordinary_linked_unstaged_code_and_notes_are_eligible_without_mutation() {
    let fixture = Fixture::new(false);
    let before = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Eligible, "{result:?}");
    assert!(result.raw().unwrap().staged.0.is_empty());
    assert!(result.reader_reason().is_none());
    assert_eq!(
        recheck_linked(&result, &fixture.tree, &fixture.enrollment).decision(),
        LinkedDecision::Eligible
    );
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn primary_actual_zero_time_refusal_reaches_named_preserve_consumer() {
    let fixture = Fixture::new(false);
    let before = fixture.inventory();
    let result = fixture.assess(Limits {
        time: Duration::ZERO,
        ..Limits::default()
    });
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert_eq!(result.reader_reason(), Some(Reason::BudgetTime));
    assert!(code(&result, "ws/vcs-unknown"));
    assert!(result.mapped().is_none());
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn primary_corrupt_referenced_head_tree_reaches_named_preserve_consumer() {
    let fixture = Fixture::new(false);
    let oid = String::from_utf8(git(&fixture.main, &["rev-parse", "HEAD^{tree}"])).unwrap();
    let oid = oid.trim();
    let path = fixture
        .main
        .join(".git/objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(path, b"corrupt stored tree").unwrap();
    let before = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert_eq!(result.reader_reason(), Some(Reason::CorruptObject));
    assert!(code(&result, "ws/vcs-unknown"));
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn primary_hidden_only_edit_is_preserved_independently_of_gitlinks() {
    let fixture = Fixture::new(false);
    git(
        &fixture.lane,
        &["update-index", "--assume-unchanged", "src/app.txt"],
    );
    let before = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert!(code(&result, "ws/linked-index-hidden"));
    assert!(!code(&result, "ws/linked-index-gitlink"));
    assert!(result.raw().unwrap().staged.0.is_empty());
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn primary_gitlink_only_is_preserved_independently_of_hidden_entries() {
    let fixture = Fixture::new(true);
    let before = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert!(code(&result, "ws/linked-index-gitlink"));
    assert!(!code(&result, "ws/linked-index-hidden"));
    assert!(result.raw().unwrap().staged.0.is_empty());
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn policy_staged_mode_only_difference_is_preserved() {
    let fixture = Fixture::new(false);
    git(
        &fixture.lane,
        &["update-index", "--chmod=+x", "src/app.txt"],
    );
    let before = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert!(code(&result, "ws/linked-index-staged"));
    assert!(!result.raw().unwrap().staged.0.is_empty());
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn policy_conservative_reuc_marker_in_checksum_valid_index_is_preserved() {
    let fixture = Fixture::new(false);
    let path = fixture.git_dir().join("index");
    let mut bytes = fs::read(&path).unwrap();
    bytes.truncate(bytes.len() - 20);
    // The original reader intentionally skips this optional extension. This
    // control establishes marker refusal, not structured REUC decoding.
    bytes.extend_from_slice(b"REUC\0\0\0\0");
    let checksum = checkpoint_gitread::sha1(&bytes).unwrap();
    bytes.extend_from_slice(&checksum);
    fs::write(path, bytes).unwrap();
    let before = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert_eq!(result.reader_reason(), None);
    assert!(code(&result, "ws/linked-index-reuc"));
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn policy_fresh_recheck_preserves_changed_shared_ref_facts() {
    let fixture = Fixture::new(false);
    let first = fixture.assess(Limits::default());
    assert_eq!(first.decision(), LinkedDecision::Eligible);
    git(&fixture.main, &["update-ref", "refs/heads/another", "HEAD"]);
    let before = fixture.inventory();
    let result = recheck_linked(&first, &fixture.tree, &fixture.enrollment);
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert!(code(&result, "ws/linked-evidence-changed"));
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn policy_verified_shared_orig_head_is_eligible_and_raw_bytes_bind_recheck() {
    let fixture = Fixture::new(false);
    let oid = String::from_utf8(git(&fixture.main, &["rev-parse", "HEAD"])).unwrap();
    let path = fixture.git_dir().join("ORIG_HEAD");
    fs::write(&path, format!("{}\r\n", oid.trim())).unwrap();
    let before = fixture.inventory();
    let first = fixture.assess(Limits::default());
    assert_eq!(first.decision(), LinkedDecision::Eligible, "{first:?}");
    assert_eq!(
        first.raw().unwrap().orig_head_only.as_ref().unwrap().count,
        0
    );
    assert_eq!(fixture.inventory(), before);
    fs::write(path, format!("{}\n", oid.trim())).unwrap();
    let changed = fixture.inventory();
    let result = recheck_linked(&first, &fixture.tree, &fixture.enrollment);
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert!(code(&result, "ws/linked-evidence-changed"));
    assert_eq!(fixture.inventory(), changed);
}

#[test]
fn policy_malformed_orig_head_is_preserved() {
    let fixture = Fixture::new(false);
    fs::write(fixture.git_dir().join("ORIG_HEAD"), b"not an object ID\n").unwrap();
    let before = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert!(code(&result, "ws/vcs-unsupported"));
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn policy_unique_orig_head_commit_is_preserved_even_with_keep_branch() {
    let fixture = Fixture::new(false);
    let tree = String::from_utf8(git(&fixture.main, &["rev-parse", "HEAD^{tree}"])).unwrap();
    let oid = git(
        &fixture.main,
        &[
            "commit-tree",
            tree.trim(),
            "-m",
            "unreferenced ORIG_HEAD history",
        ],
    );
    fs::write(fixture.git_dir().join("ORIG_HEAD"), oid).unwrap();
    let before = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert!(code(&result, "ws/linked-orig-head"));
    assert!(result.raw().unwrap().orig_head_only.as_ref().unwrap().count > 0);
    assert_eq!(fixture.inventory(), before);
}

#[test]
fn policy_empty_local_refs_is_observed_but_nonempty_local_refs_is_preserved() {
    let fixture = Fixture::new(false);
    let refs = fixture.git_dir().join("refs");
    fs::create_dir_all(&refs).unwrap();
    let before = fixture.inventory();
    let first = fixture.assess(Limits::default());
    assert_eq!(first.decision(), LinkedDecision::Eligible, "{first:?}");
    assert!(first.raw().unwrap().admin.empty_refs_directory);
    assert_eq!(fixture.inventory(), before);
    fs::create_dir(refs.join("worktree")).unwrap();
    let changed = fixture.inventory();
    let result = fixture.assess(Limits::default());
    assert_eq!(result.decision(), LinkedDecision::Preserve);
    assert!(code(&result, "ws/vcs-unsupported"));
    assert_eq!(fixture.inventory(), changed);
}
