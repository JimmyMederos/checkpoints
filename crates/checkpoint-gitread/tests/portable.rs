//! Real Git fixtures without shell scripts or Unix-only paths. One explicit
//! refusal control plants and removes a real directory symlink.
//! Production reads use only the public reader API; Git is the fixture/oracle.
#![cfg(any(target_os = "linux", windows))]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_fs::PlatformRootedDir;
use checkpoint_gitread::{hash_object, GitRepo, Limits, Oid, Reason, RepoKind, Result};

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

/// Every `(path, blob)` of HEAD's tree, as the reader gives them.
fn checkout(repo: &GitRepo) -> Result<Vec<(String, Vec<u8>)>> {
    let commit = repo.resolve_commit("HEAD")?.expect("a born HEAD");
    let mut rows = Vec::new();
    repo.visit_tree(&repo.commit_tree(&commit)?, &mut |row| {
        rows.push(row);
        Ok(())
    })?;
    rows.into_iter()
        .map(|row| {
            Ok((
                String::from_utf8(row.path).unwrap(),
                repo.read_blob(&row.oid)?,
            ))
        })
        .collect()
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
    assert!(f.open(&f.repo).resolve_commit("HEAD").unwrap().is_some());
    let repo = open(
        &f.repo,
        Limits {
            max_object: u64::MAX,
            ..Limits::default()
        },
    );
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| repo.resolve_commit("HEAD")));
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
fn linked_worktree_location_and_head_match_git() {
    let f = Fixture::new("linked");
    let sibling = linked_fixture(&f);
    std::fs::write(sibling.join("modified"), b"sibling-only commit\n").unwrap();
    let detached = f.commit(&sibling, "sibling only");
    let main = f.open(&f.repo);
    assert_eq!(main.location().kind, RepoKind::Standalone);
    assert_eq!(main.head().unwrap().oid, Some(f.oid(&f.repo, "HEAD")));
    assert_eq!(main.head().unwrap().branch.as_deref(), Some("main"));
    let linked = f.open(&sibling);
    assert_eq!(linked.location().kind, RepoKind::Linked);
    assert!(linked.location().linked);
    assert_eq!(linked.location().common_dir, main.location().common_dir);
    assert_eq!(linked.head().unwrap().oid, Some(detached));
    assert!(linked.head().unwrap().detached);
    assert!(checkout(&linked)
        .unwrap()
        .contains(&("modified".to_string(), b"sibling-only commit\n".to_vec())));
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
fn packed_objects_and_packed_refs_read_as_git_s() {
    let f = Fixture::new("packed");
    f.seed();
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
    for name in ["main", "refs/heads/main", "fixture-tag"] {
        assert_eq!(reader.resolve_commit(name).unwrap(), Some(tip), "{name}");
    }
    // Every revision's blob, most of them deltas.
    for back in 0..12 {
        let name = format!("HEAD~{back}:modified");
        let bytes = reader.read_blob(&f.oid(&f.repo, &name)).unwrap();
        assert_eq!(bytes, f.git(&f.repo, ["cat-file", "blob", &name]), "{name}");
    }
    assert_eq!(checkout(&reader).unwrap().len(), 4);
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
        reader.commit_tree(&claimed).unwrap_err().reason,
        Reason::InflateBomb
    );
}

#[test]
fn damaged_stored_trees_refuse_the_visit() {
    for name in ["HEAD^{tree}", "HEAD:dir"] {
        for remove in [false, true] {
            let f = Fixture::new("tree");
            f.seed();
            let expected: Vec<_> = ["deleted", "dir/kept", "modified", "staged"]
                .map(|name| (name.to_string(), format!("base {name}\n").into_bytes()))
                .into();
            assert_eq!(checkout(&f.open(&f.repo)).unwrap(), expected);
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
            assert_eq!(
                checkout(&f.open(&f.repo)).unwrap_err().reason,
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
    assert_eq!(repo.location().git_dir_text, ".git");
    assert_eq!(repo.location().common_dir_text, ".git");
    assert_eq!(repo.read_blob(&oid).unwrap(), body);
    let repo = open(
        fixture.repo.as_path(),
        Limits {
            memory: exact - 1,
            ..Limits::default()
        },
    );
    assert_eq!(
        repo.read_blob(&oid).unwrap_err().reason,
        Reason::BudgetMemory
    );
    let error = fixture
        .open(fixture.repo.as_path())
        .commit_tree(&oid)
        .unwrap_err();
    assert_eq!(error.reason, Reason::CorruptObject);
    assert!(error.detail.contains("not a commit"), "{error}");
}

#[test]
fn checksum_validation_precedes_header_validation_on_public_read() {
    let fixture = Fixture::new("loose-inflate");
    let oid = hash_object("blob", b"unrelated requested identity").unwrap();
    let mut compressed = compress_to_vec_zlib(b"no object header", 6);
    install_loose_object(fixture.repo.as_path(), oid, &compressed);
    let error = fixture
        .open(fixture.repo.as_path())
        .read_blob(&oid)
        .unwrap_err();
    assert_eq!(error.reason, Reason::CorruptObject);
    assert!(error.to_string().contains("no header"));
    *compressed.last_mut().unwrap() ^= 1;
    install_loose_object(fixture.repo.as_path(), oid, &compressed);
    let error = fixture
        .open(fixture.repo.as_path())
        .read_blob(&oid)
        .unwrap_err();
    assert_eq!(error.reason, Reason::CorruptObject);
    assert!(
        error.to_string().contains("inflate failed"),
        "checksum must fail before header: {error}"
    );
}
