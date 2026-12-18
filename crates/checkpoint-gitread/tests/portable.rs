//! Real Git fixtures without shell scripts or Unix-only paths. One explicit
//! refusal control plants and removes a real directory symlink.
//! Production reads use only the public reader API; Git is the fixture/oracle.
#![cfg(any(target_os = "linux", windows))]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_fs::PlatformRootedDir;
use checkpoint_gitread::{
    hash_object, ChangeKind, GitRepo, Limits, Oid, ReachOpts, Reason, RefSet, ReflogScope,
    RepoKind, StatusOptions, WorktreeChangeKind,
};

use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::core::DecompressorOxide;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let parent = std::env::var_os("CKPT_GITREAD_SCRATCH")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        assert!(parent.is_absolute(), "fixture parent must be absolute");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = parent.join(format!(
            "gitread-portable-{tag}-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // Exclusive creation: cleanup owns only this newly created directory.
        std::fs::create_dir(&root).unwrap();
        let fixture = Self {
            repo: root.join("repo"),
            root,
        };
        std::fs::create_dir(&fixture.repo).unwrap();
        std::fs::create_dir(fixture.root.join("empty-hooks")).unwrap();
        std::fs::create_dir(fixture.root.join("empty-template")).unwrap();
        std::fs::write(fixture.root.join("empty.config"), b"").unwrap();
        let mut init = fixture.command(&fixture.repo);
        init.args(["init", "-q", "-b", "main", "--object-format=sha1"])
            .arg("--template")
            .arg(fixture.root.join("empty-template"));
        run(init);
        fixture.git(&fixture.repo, ["config", "core.autocrlf", "false"]);
        fixture.git(&fixture.repo, ["config", "core.filemode", "false"]);
        fixture.git(&fixture.repo, ["config", "core.logallrefupdates", "true"]);
        fixture
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = Command::new("git");
        command.current_dir(dir);
        // Child-only changes: parallel tests retain the parent's environment.
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                command.env_remove(key);
            }
        }
        command
            .env("GIT_CONFIG_GLOBAL", self.root.join("empty.config"))
            .env("GIT_CONFIG_SYSTEM", self.root.join("empty.config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "portable fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "portable fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .args([
                "-c",
                "core.fsmonitor=",
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.filemode=false",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-c")
            .arg(format!(
                "core.hooksPath={}",
                self.root
                    .join("empty-hooks")
                    .to_str()
                    .unwrap()
                    .replace('\\', "/")
            ))
            .arg("-c")
            .arg(format!(
                "core.attributesFile={}",
                self.root
                    .join("empty.config")
                    .to_str()
                    .unwrap()
                    .replace('\\', "/")
            ));
        command
    }

    fn git<I, S>(&self, dir: &Path, args: I) -> Vec<u8>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.command(dir);
        command.args(args);
        run(command)
    }

    fn oid(&self, dir: &Path, name: &str) -> Oid {
        let bytes = self.git(dir, ["rev-parse", "--verify", name]);
        Oid::from_hex(std::str::from_utf8(&bytes).unwrap().trim().as_bytes()).unwrap()
    }

    fn commit(&self, dir: &Path, message: &str) -> Oid {
        self.git(dir, ["add", "."]);
        self.git(dir, ["commit", "-qm", message]);
        self.oid(dir, "HEAD")
    }

    fn seed(&self) -> Oid {
        std::fs::create_dir(self.repo.join("dir")).unwrap();
        for name in ["staged", "modified", "deleted", "dir/kept"] {
            std::fs::write(self.repo.join(name), format!("base {name}\n")).unwrap();
        }
        self.commit(&self.repo, "base")
    }

    fn open(&self, path: &Path) -> GitRepo {
        open(path, Limits::default())
    }
}

fn run(mut command: Command) -> Vec<u8> {
    let description = format!("{command:?}");
    let output = command
        .output()
        .expect("trusted Git is required, never skipped");
    assert!(
        output.status.success(),
        "{description}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn open(path: &Path, limits: Limits) -> GitRepo {
    let held = PlatformRootedDir::open(path).expect("real rooted backend required");
    GitRepo::open(&held, limits).expect("open generated repository")
}

#[cfg(windows)]
// On Windows this clears only FILE_ATTRIBUTE_READONLY on owned fixture files;
// it does not change Unix permission bits. The helper is absent on Unix.
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(path: &Path) {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    assert!(
        !metadata.file_type().is_symlink(),
        "fixture contains no links"
    );
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            clear_readonly(&entry.unwrap().path());
        }
    } else if metadata.permissions().readonly() {
        let mut permissions = metadata.permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if std::env::var_os("CKPT_GITREAD_KEEP").is_some() {
            eprintln!("retained portable fixture: {}", self.root.display());
            return;
        }
        #[cfg(windows)]
        clear_readonly(&self.root);
        if let Err(error) = checkpoint_testdir::remove_tree(&self.root) {
            if std::thread::panicking() {
                eprintln!("fixture cleanup failed at {}: {error}", self.root.display());
            } else {
                panic!("fixture cleanup failed at {}: {error}", self.root.display());
            }
        }
    }
}

#[test]
fn unrepresentable_loose_object_limit_is_a_public_refusal() {
    let f = Fixture::new("loose-limit");
    f.seed();
    let ordinary = f.open(&f.repo);
    let staged_answer = ordinary.head_vs_index().unwrap();
    let (staged, unmerged) = &*staged_answer;
    assert!(staged.is_empty() && unmerged.is_empty());
    let repo = open(
        &f.repo,
        Limits {
            max_object: u64::MAX,
            ..Limits::default()
        },
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| repo.head_vs_index()));
    assert!(
        result.is_ok(),
        "loose object limit arithmetic must not panic"
    );
    let error = result
        .unwrap()
        .expect_err("unsupported loose cap must be a typed refusal");
    assert_eq!(error.reason, Reason::BudgetSize);
    assert!(error.detail.contains("loose input limit"), "{error:?}");
}

#[test]
fn unrepresentable_time_limit_is_a_public_refusal() {
    let f = Fixture::new("clock-range");
    let held = PlatformRootedDir::open(&f.repo).unwrap();
    let limits = Limits {
        time: std::time::Duration::MAX,
        ..Limits::default()
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        GitRepo::open(&held, limits)
    }))
    .expect("public open must not panic for an unsupported clock range");
    let error = result.err().expect("unsupported clock range must refuse");
    assert_eq!(error.reason, Reason::BudgetTime);
    assert!(error.detail.contains("supported range"));
}

#[test]
fn status_matches_git_for_staged_modified_deleted_and_untracked_files() {
    let f = Fixture::new("status");
    f.seed();
    std::fs::write(f.repo.join("staged"), b"staged version\n").unwrap();
    f.git(&f.repo, ["add", "staged"]);
    std::fs::write(f.repo.join("staged"), b"later worktree version\n").unwrap();
    std::fs::write(f.repo.join("modified"), b"modified, longer bytes\n").unwrap();
    std::fs::remove_file(f.repo.join("deleted")).unwrap();
    std::fs::write(f.repo.join("untracked"), b"unsaved\n").unwrap();
    let oracle = f.git(
        &f.repo,
        ["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    );
    assert_eq!(
        oracle,
        b" D deleted\0 M modified\0MM staged\0?? untracked\0"
    );
    let reader = f.open(&f.repo);
    let index_before = std::fs::read(f.repo.join(".git/index")).unwrap();
    let status = reader.status(StatusOptions { untracked: true }).unwrap();
    assert_eq!(status.staged.len(), 1);
    assert_eq!(status.staged[0].path, b"staged");
    assert_eq!(status.staged[0].kind, ChangeKind::Modified);
    let worktree: Vec<_> = status
        .worktree
        .iter()
        .map(|c| (c.path.as_slice(), c.kind))
        .collect();
    assert_eq!(
        worktree,
        [
            (b"deleted".as_slice(), WorktreeChangeKind::Deleted),
            (b"modified".as_slice(), WorktreeChangeKind::Modified),
            (b"staged".as_slice(), WorktreeChangeKind::Modified),
        ]
    );
    assert_eq!(status.untracked, Some(vec![b"untracked".to_vec()]));
    assert!(status.unmerged.is_empty() && status.hidden.is_empty() && status.gitlinks.is_empty());
    assert!(status.intent_to_add.is_empty());
    let divergent = reader.staged_divergent().unwrap();
    assert_eq!(divergent.len(), 1);
    assert_eq!(divergent[0].path, b"staged");
    assert_eq!(
        std::fs::read(f.repo.join(".git/index")).unwrap(),
        index_before
    );
    assert!(!f.repo.join(".git/index.lock").exists());
}

#[test]
fn linked_worktree_refs_stash_and_reflog_history_match_git() {
    let f = Fixture::new("linked");
    let base = f.seed();
    std::fs::write(f.repo.join("modified"), b"second commit\n").unwrap();
    let tip = f.commit(&f.repo, "second");
    std::fs::write(f.repo.join("modified"), b"stash bytes\n").unwrap();
    f.git(&f.repo, ["stash", "push", "-qm", "portable stash"]);
    let stash = f.oid(&f.repo, "refs/stash");
    let sibling = f.root.join("sibling");
    let mut add = f.command(&f.repo);
    add.args(["worktree", "add", "--detach"])
        .arg(&sibling)
        .arg("HEAD");
    run(add);
    std::fs::write(sibling.join("modified"), b"sibling-only commit\n").unwrap();
    let lost = f.commit(&sibling, "sibling only");
    f.git(&sibling, ["checkout", "-q", "--detach", &tip.to_hex()]);

    let reader = f.open(&f.repo);
    assert_eq!(reader.location().kind, RepoKind::Standalone);
    assert_eq!(reader.head().unwrap().oid, Some(tip));
    assert_eq!(reader.head().unwrap().branch.as_deref(), Some("main"));
    assert_eq!(
        reader.refs().unwrap().get("refs/heads/main").unwrap().oid,
        tip
    );
    assert_eq!(reader.stashes().unwrap()[0].oid, stash);
    let reach = reader
        .reach(&[RefSet::Head], &[RefSet::Oid(base)], ReachOpts::default())
        .unwrap();
    assert_eq!(reach.count, 1);
    assert_eq!(reach.ids, [tip]);
    assert!(!reach.ids_truncated);
    let head_log = f.git(&f.repo, ["reflog", "show", "--format=%H", "HEAD"]);
    assert_eq!(
        reader.reflog("HEAD").unwrap().unwrap().len(),
        head_log
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .count()
    );
    for (scope, args) in [
        (
            ReflogScope::Current,
            vec![
                "rev-list",
                "--single-worktree",
                "--reflog",
                "--not",
                "--glob=refs/*",
            ],
        ),
        (
            ReflogScope::AllWorktrees,
            vec!["rev-list", "--reflog", "--not", "--glob=refs/*"],
        ),
    ] {
        let oracle = f.git(&f.repo, args);
        let expected: BTreeSet<_> = oracle
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| Oid::from_hex(line).unwrap())
            .collect();
        let actual = reader.reflog_only(scope, ReachOpts::default()).unwrap();
        assert_eq!(actual.count as usize, expected.len());
        assert_eq!(
            actual.ids.iter().copied().collect::<BTreeSet<_>>(),
            expected
        );
        assert!(!actual.ids_truncated);
        if scope == ReflogScope::AllWorktrees {
            assert!(
                actual.ids.contains(&lost),
                "sibling-only history must be observed"
            );
        } else {
            assert!(!actual.ids.contains(&lost));
        }
    }
    let worktrees = reader.worktrees().unwrap();
    assert_eq!(worktrees.len(), 2);
    assert_eq!(worktrees.iter().filter(|w| w.is_current).count(), 1);
    let linked = f.open(&sibling);
    assert_eq!(linked.location().kind, RepoKind::Linked);
    assert!(linked.location().linked);
    assert_eq!(linked.location().common_dir, reader.location().common_dir);
    assert_eq!(linked.head().unwrap().oid, Some(tip));
    assert!(linked.head().unwrap().detached);
    assert!(linked
        .status(StatusOptions::default())
        .unwrap()
        .modified()
        .unwrap()
        .is_empty());
}

fn linked_fixture(f: &Fixture) -> PathBuf {
    f.seed();
    let sibling = f.root.join("sibling");
    let mut add = f.command(&f.repo);
    add.args(["worktree", "add", "--detach"])
        .arg(&sibling)
        .arg("HEAD");
    run(add);
    assert_eq!(
        std::fs::read(f.repo.join(".git/worktrees/sibling/commondir")).unwrap(),
        b"../..\n"
    );
    let reader = f.open(&sibling);
    assert_eq!(reader.location().kind, RepoKind::Linked);
    sibling
}

fn open_refusal(path: &Path) -> checkpoint_gitread::CannotTell {
    let held = PlatformRootedDir::open(path).unwrap();
    GitRepo::open(&held, Limits::default())
        .err()
        .expect("tampered linked repository must refuse")
}

#[test]
fn linked_common_directory_requires_the_held_registry_identity() {
    let f = Fixture::new("wrong-registry");
    let sibling = linked_fixture(&f);
    let other = f.root.join("other-common");
    std::fs::create_dir_all(other.join("worktrees/sibling")).unwrap();
    std::fs::write(
        f.repo.join(".git/worktrees/sibling/commondir"),
        format!("{}\n", other.to_str().unwrap().replace('\\', "/")),
    )
    .unwrap();
    let error = open_refusal(&sibling);
    assert_eq!(error.reason, Reason::Worktree);
    assert!(error
        .detail
        .contains("is not the git directory named by .git"));
}

#[test]
fn linked_registry_backlink_requires_the_held_worktree_identity() {
    let f = Fixture::new("wrong-backlink");
    let sibling = linked_fixture(&f);
    let wrong = format!("{}/.git\n", f.repo.to_str().unwrap().replace('\\', "/"));
    std::fs::write(f.repo.join(".git/worktrees/sibling/gitdir"), wrong).unwrap();
    let error = open_refusal(&sibling);
    assert_eq!(error.reason, Reason::Worktree);
    assert_eq!(
        error.detail,
        "the registry entry points at a different work tree"
    );
}

#[test]
fn linked_common_directory_never_follows_a_symlink_in_the_registry_walk() {
    let f = Fixture::new("registry-symlink");
    let sibling = linked_fixture(&f);
    let registry_parent = f.repo.join(".git/worktrees");
    let parked = f.repo.join(".git/parked-worktrees");
    std::fs::rename(&registry_parent, &parked).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&parked, &registry_parent).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&parked, &registry_parent).unwrap();
    let held = PlatformRootedDir::open(&sibling).unwrap();
    let result = GitRepo::open(&held, Limits::default());
    // Remove the link itself before the ordinary fixture cleanup can run.
    #[cfg(unix)]
    std::fs::remove_file(&registry_parent).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&registry_parent).unwrap();
    std::fs::rename(&parked, &registry_parent).unwrap();
    let error = result.err().expect("symlinked registry parent must refuse");
    #[cfg(unix)]
    assert_eq!(error.reason, Reason::Layout);
    #[cfg(windows)]
    assert_eq!(error.reason, Reason::Io);
    assert!(error.detail.contains("worktrees"), "{error}");
    assert_eq!(
        std::fs::read(f.repo.join(".git/worktrees/sibling/commondir")).unwrap(),
        b"../..\n"
    );
}

#[test]
fn packed_objects_and_packed_refs_preserve_exact_history_and_status() {
    let f = Fixture::new("packed");
    let base = f.seed();
    for i in 0..12 {
        let data = format!("{}\nrevision {i}\n", "repeated content\n".repeat(2048));
        std::fs::write(f.repo.join("modified"), data).unwrap();
        f.commit(&f.repo, &format!("revision {i}"));
    }
    let tip = f.oid(&f.repo, "HEAD");
    f.git(&f.repo, ["tag", "-a", "fixture-tag", "-m", "tag"]);
    f.git(&f.repo, ["repack", "-adf", "--window=10", "--depth=10"]);
    f.git(&f.repo, ["pack-refs", "--all"]);
    let tip_hex = tip.to_hex();
    assert!(
        !f.repo
            .join(".git/objects")
            .join(&tip_hex[..2])
            .join(&tip_hex[2..])
            .exists(),
        "fixture must read packed HEAD"
    );
    assert!(std::fs::read_dir(f.repo.join(".git/objects/pack"))
        .unwrap()
        .any(|e| e.unwrap().path().extension() == Some(OsStr::new("pack"))));
    assert!(f.repo.join(".git/packed-refs").is_file());
    let reader = f.open(&f.repo);
    assert_eq!(reader.branch_tip("main").unwrap(), Some(tip));
    assert!(reader.commit_exists(&tip).unwrap());
    assert_eq!(
        reader.resolve_set(&RefSet::Tags).unwrap().as_slice(),
        &[tip]
    );
    let actual = reader
        .reach(&[RefSet::Head], &[RefSet::Oid(base)], ReachOpts::default())
        .unwrap();
    let oracle = f.git(
        &f.repo,
        ["rev-list", "HEAD", &format!("^{}", base.to_hex())],
    );
    let expected: BTreeSet<_> = oracle
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| Oid::from_hex(line).unwrap())
        .collect();
    assert_eq!(actual.count, 12);
    assert_eq!(
        actual.ids.iter().copied().collect::<BTreeSet<_>>(),
        expected
    );
    assert!(!actual.ids_truncated);
    assert!(reader.head_vs_index().unwrap().0.is_empty());
    assert!(reader
        .status(StatusOptions::default())
        .unwrap()
        .modified()
        .unwrap()
        .is_empty());
}

#[test]
fn damaged_index_checksum_is_a_typed_public_refusal() {
    let f = Fixture::new("index");
    f.seed();
    assert_eq!(f.open(&f.repo).index().unwrap().entries.len(), 4);
    let index_path = f.repo.join(".git/index");
    let mut index = std::fs::read(&index_path).unwrap();
    *index.last_mut().unwrap() ^= 1;
    std::fs::write(index_path, index).unwrap();
    assert_eq!(
        f.open(&f.repo).index().unwrap_err().reason,
        Reason::CorruptIndex
    );
    assert_eq!(
        f.open(&f.repo)
            .status(StatusOptions::default())
            .unwrap_err()
            .reason,
        Reason::CorruptIndex
    );
}

#[test]
fn loose_object_expansion_limit_is_a_typed_public_refusal() {
    let f = Fixture::new("bomb");
    f.seed();
    let claimed = Oid([0x77; 20]);
    let mut body = b"commit 100\0".to_vec();
    body.extend(vec![b'a'; 128 << 10]);
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&body, 6);
    let hex = claimed.to_hex();
    let directory = f.repo.join(".git/objects").join(&hex[..2]);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(&hex[2..]), compressed).unwrap();
    let reader = open(
        &f.repo,
        Limits {
            max_object: 4096,
            ..Limits::default()
        },
    );
    assert_eq!(
        reader.commit_exists(&claimed).unwrap_err().reason,
        Reason::InflateBomb
    );
}

#[test]
fn matching_stored_trees_are_still_validated_before_omitting_output() {
    for name in ["HEAD^{tree}", "HEAD:dir"] {
        for remove in [false, true] {
            let f = Fixture::new("tree");
            f.seed();
            let before = f.open(&f.repo);
            assert!(before.head_vs_index().unwrap().0.is_empty());
            assert!(before.staged_divergent().unwrap().is_empty());
            drop(before);
            let hex = f.oid(&f.repo, name).to_hex();
            let object = f.repo.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
            assert!(object.is_file(), "fixture requires the loose matching tree");
            #[cfg(windows)]
            clear_readonly(&object);
            std::fs::remove_file(&object).unwrap();
            let reason = if remove {
                Reason::MissingObject
            } else {
                std::fs::write(&object, b"damaged zlib stream").unwrap();
                Reason::CorruptObject
            };
            let reader = f.open(&f.repo);
            assert_eq!(
                reader.head_vs_index().unwrap_err().reason,
                reason,
                "{name}, remove={remove}"
            );
            assert_eq!(
                reader.status(StatusOptions::default()).unwrap_err().reason,
                reason,
                "{name}, remove={remove}"
            );
            assert_eq!(
                reader.staged_divergent().unwrap_err().reason,
                reason,
                "{name}, remove={remove}"
            );
        }
    }
}

// Loose-object public controls use the same portable, isolated Git fixture.
fn install_loose_object(root: &Path, oid: Oid, compressed: &[u8]) {
    let hex = oid.to_hex();
    let dir = root.join(".git/objects").join(&hex[..2]);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(&hex[2..]);
    if path.exists() {
        std::fs::remove_file(&path).unwrap();
    }
    std::fs::write(path, compressed).unwrap();
}

#[test]
fn actual_loose_read_uses_caller_budget_and_can_admit_a_small_decode() {
    let fixture = Fixture::new("loose-inflate");
    let body = b"body";
    let oid = hash_object("blob", body).unwrap();
    let raw = b"blob 4\0body";
    let compressed = compress_to_vec_zlib(raw, 6);
    install_loose_object(fixture.repo.as_path(), oid, &compressed);
    // This narrow public witness isolates decoder admission. Empty config owns
    // no entry/string payload; a standalone repository retains exactly the two
    // ".git" location strings (repo.rs location_memory.string calls). Backend
    // handles and Retained/Arc bookkeeping are outside managed payload.
    std::fs::write(fixture.repo.join(".git/config"), b"").unwrap();
    let initial = compressed.len() * 2;
    let repository_payload = (2 * b".git".len()) as u64;
    let decoder_payload =
        (std::mem::size_of::<DecompressorOxide>() + initial + compressed.len()) as u64;
    let exact = repository_payload + decoder_payload;
    assert!(
        exact < compressed.len() as u64 * 1032,
        "the old heuristic would refuse this newly admitted tiny decode"
    );
    let repo = open(
        fixture.repo.as_path(),
        Limits {
            memory: exact,
            ..Limits::default()
        },
    );
    assert!(repo.config().entries().is_empty());
    assert_eq!(repo.location().git_dir_text, ".git");
    assert_eq!(repo.location().common_dir_text, ".git");
    assert!(
        !repo.commit_exists(&oid).unwrap(),
        "known valid blob is not a commit"
    );
    let repo = open(
        fixture.repo.as_path(),
        Limits {
            memory: exact - 1,
            ..Limits::default()
        },
    );
    assert_eq!(
        repo.commit_exists(&oid).unwrap_err().reason,
        Reason::BudgetMemory
    );
    assert!(!fixture
        .open(fixture.repo.as_path())
        .commit_exists(&oid)
        .unwrap());
}

#[test]
fn checksum_validation_precedes_header_validation_on_public_read() {
    let fixture = Fixture::new("loose-inflate");
    let oid = hash_object("blob", b"unrelated requested identity").unwrap();
    let mut compressed = compress_to_vec_zlib(b"no object header", 6);
    install_loose_object(fixture.repo.as_path(), oid, &compressed);
    let error = fixture
        .open(fixture.repo.as_path())
        .commit_exists(&oid)
        .unwrap_err();
    assert_eq!(error.reason, Reason::CorruptObject);
    assert!(error.to_string().contains("no header"));
    *compressed.last_mut().unwrap() ^= 1;
    install_loose_object(fixture.repo.as_path(), oid, &compressed);
    let error = fixture
        .open(fixture.repo.as_path())
        .commit_exists(&oid)
        .unwrap_err();
    assert_eq!(error.reason, Reason::CorruptObject);
    assert!(
        error.to_string().contains("inflate failed"),
        "checksum must fail before header: {error}"
    );
}

#[test]
fn real_git_loose_status_and_history_remain_exact() {
    let fixture = Fixture::new("loose-inflate");
    let root = fixture.repo.as_path();
    std::fs::create_dir(root.join("dir")).unwrap();
    std::fs::write(root.join("dir/file"), b"tracked\n").unwrap();
    fixture.git(root, ["add", "."]);
    fixture.git(root, ["commit", "-qm", "loose fixture"]);
    let oid = fixture.oid(root, "HEAD");
    let repo = fixture.open(root);
    assert!(repo.commit_exists(&oid).unwrap());
    let staged_answer = repo.head_vs_index().unwrap();
    let (staged, conflicts) = &*staged_answer;
    assert!(staged.is_empty() && conflicts.is_empty());
    assert!(repo
        .status(StatusOptions::default())
        .unwrap()
        .staged
        .is_empty());
    let reach = repo.reach_oids(&[oid], &[], ReachOpts::default()).unwrap();
    assert_eq!(reach.count, 1);
    std::fs::write(root.join("dir/file"), b"changed\n").unwrap();
    assert_eq!(
        repo.status(StatusOptions::default())
            .unwrap()
            .worktree
            .len(),
        1
    );
}
