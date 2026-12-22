//! H204: a store inside a Git repository is kept out of Git's reach.
//! `git clean -fd` deletes what is untracked and not ignored, and
//! `git add -A` stages it, whatever ckpt saved in it included.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use super::support::BIN;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

const ADDED: &str = "info/exclude, so that Git leaves the store alone";

struct Repo {
    _temp: TempDir,
    top: PathBuf,
}

fn say(command: &mut Command) -> (i32, String, String) {
    let out = command.output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let (code, out, err) = say(Command::new("git")
        .current_dir(cwd)
        .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env_remove("GIT_DIR")
        .env("GIT_CONFIG_GLOBAL", "")
        .env("GIT_CONFIG_NOSYSTEM", "1"));
    assert_eq!(code, 0, "git {args:?}: {out}{err}");
    out
}

/// `ckpt <args>` in `cwd`, which must succeed: what it printed.
fn ckpt(cwd: &Path, args: &[&str]) -> String {
    let (code, out, err) = say(Command::new(BIN)
        .current_dir(cwd)
        .args(args)
        .env_remove("CHECKPOINT_ENV_KEY"));
    assert_eq!(code, 0, "ckpt {args:?}: {out}{err}");
    assert_eq!(err, "", "ckpt {args:?}");
    out
}

fn json(cwd: &Path, args: &[&str], key: &str) -> Option<checkpoint_format::JsonValue> {
    let out = ckpt(cwd, &[args, &["--json"]].concat());
    let doc = checkpoint_format::parse_json(out.trim()).unwrap();
    doc.as_object().unwrap().get(key).cloned()
}

impl Repo {
    fn new(tag: &str) -> Repo {
        let temp = TempDir::new(tag);
        let top = temp.0.join("repo");
        fs::create_dir_all(&top).unwrap();
        git(&top, &["init", "-q", "-b", "main"]);
        fs::write(top.join("a.txt"), "a\n").unwrap();
        git(&top, &["add", "a.txt"]);
        git(&top, &["commit", "-q", "-m", "one"]);
        Repo { _temp: temp, top }
    }

    fn exclude(&self) -> PathBuf {
        self.top.join(".git/info/exclude")
    }

    /// A project as an older ckpt left it: nothing excludes the store.
    fn unexcluded(tag: &str) -> Repo {
        let repo = Repo::new(tag);
        ckpt(&repo.top, &["init", "--project", "p"]);
        fs::write(repo.exclude(), "").unwrap();
        repo
    }
}

/// Neither of the two commands takes a file of `store`.
fn out_of_reach(cwd: &Path, store: &Path) {
    let config = fs::read(store.join("store.json")).unwrap();
    git(cwd, &["clean", "-fd"]);
    assert_eq!(fs::read(store.join("store.json")).unwrap(), config);
    git(cwd, &["add", "-A"]);
    let staged = git(cwd, &["ls-files"]);
    assert!(!staged.contains(".checkpoints"), "{staged}");
}

#[test]
fn h204_init_keeps_the_store_from_git_clean_and_git_add() {
    let repo = Repo::new("gx-init");
    fs::write(repo.top.join(".env"), "TOKEN=secret\n").unwrap();
    let said = ckpt(&repo.top, &["init", "--project", "p"]);
    assert_eq!(said.matches(ADDED).count(), 1, "{said}");
    assert!(said.contains("added /.checkpoints to"), "{said}");
    let saved = ckpt(&repo.top, &["save"]);
    assert!(!saved.contains("exclude"), "{saved}");
    out_of_reach(&repo.top, &repo.top.join(".checkpoints"));
    ckpt(&repo.top, &["verify"]);
}

#[test]
fn h204_the_line_names_the_one_store_of_a_project_below_the_top() {
    let repo = Repo::new("gx-sub");
    // `[1]` is a pattern to Git unless it is escaped.
    let project = repo.top.join("apps/web [1]");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("b.txt"), "b\n").unwrap();
    ckpt(&project, &["init", "--project", "p"]);
    out_of_reach(&project, &project.join(".checkpoints"));
    out_of_reach(&repo.top, &project.join(".checkpoints"));
    // The same path further down, and a store at the top, are not its own.
    for other in ["x/apps/web [1]/.checkpoints", ".checkpoints"] {
        let other = repo.top.join(other);
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("f"), "f\n").unwrap();
    }
    git(&repo.top, &["add", "-A"]);
    assert_eq!(
        git(&repo.top, &["ls-files", "--", "*checkpoints*"]),
        ".checkpoints/f\nx/apps/web [1]/.checkpoints/f\n"
    );
}

#[test]
fn h204_a_linked_worktree_uses_the_exclude_file_of_its_repository() {
    let repo = Repo::new("gx-worktree");
    git(
        &repo.top,
        &["worktree", "add", "-q", "--detach", "../linked"],
    );
    let linked = repo.top.parent().unwrap().join("linked");
    ckpt(&linked, &["init", "--project", "p"]);
    out_of_reach(&linked, &linked.join(".checkpoints"));
    let text = fs::read_to_string(repo.exclude()).unwrap();
    assert!(text.ends_with("/.checkpoints\n"), "{text}");
}

#[test]
fn h204_the_exclude_file_keeps_its_content_and_line_endings_and_gets_one_line() {
    let repo = Repo::new("gx-bytes");
    fs::write(repo.exclude(), b"# mine \xff\r\n*.log\r\n").unwrap();
    for _ in 0..2 {
        ckpt(&repo.top, &["init", "--project", "p"]);
        ckpt(&repo.top, &["save", "--allow-unchanged"]);
    }
    assert_eq!(
        fs::read(repo.exclude()).unwrap(),
        b"# mine \xff\r\n*.log\r\n\r\n/.checkpoints\r\n"
    );
}

#[test]
fn h204_a_store_that_git_ignores_already_or_has_no_repository_gets_nothing() {
    let repo = Repo::new("gx-ignored");
    fs::write(repo.top.join(".gitignore"), ".checkpoints/\n").unwrap();
    let before = fs::read(repo.exclude()).unwrap();
    let said = ckpt(&repo.top, &["init", "--project", "p"]);
    assert!(!said.contains("exclude"), "{said}");
    assert_eq!(fs::read(repo.exclude()).unwrap(), before);

    let bare = TempDir::new("gx-no-git");
    assert_eq!(json(&bare.0, &["init"], "store_exclude"), None);
    let said = ckpt(&bare.0, &["save"]);
    assert!(!said.contains("Git"), "{said}");
}

#[test]
fn h204_save_heals_an_older_store_and_says_so_once() {
    let repo = Repo::unexcluded("gx-heal");
    let said = ckpt(&repo.top, &["save"]);
    assert_eq!(said.matches(ADDED).count(), 1, "{said}");
    out_of_reach(&repo.top, &repo.top.join(".checkpoints"));
    let said = ckpt(&repo.top, &["save", "--allow-unchanged"]);
    assert!(!said.contains("exclude"), "{said}");

    fs::write(repo.exclude(), "").unwrap();
    let told = json(&repo.top, &["save"], "store_exclude").unwrap();
    let told = told.as_object().unwrap();
    assert_eq!(told.get("added").unwrap().as_str(), Some("/.checkpoints"));
    assert_eq!(told.get("tracked").unwrap().as_bool(), Some(false));
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn h204_ws_new_heals_an_older_store_and_a_dry_run_writes_nothing() {
    let repo = Repo::unexcluded("gx-ws-new");
    let said = ckpt(&repo.top, &["ws", "new", "one", "--dry-run"]);
    assert!(!said.contains("exclude"), "{said}");
    assert_eq!(fs::read(repo.exclude()).unwrap(), b"");
    let said = ckpt(&repo.top, &["ws", "new", "one"]);
    assert_eq!(said.matches(ADDED).count(), 1, "{said}");
    out_of_reach(&repo.top, &repo.top.join(".checkpoints"));
    let said = ckpt(&repo.top, &["ws", "new", "two"]);
    assert!(!said.contains(ADDED), "{said}");
}

#[test]
fn h204_a_tracked_store_is_said_with_a_command_that_works_and_the_index_is_left() {
    let repo = Repo::unexcluded("gx-tracked");
    git(&repo.top, &["add", "-A"]);
    let index = git(&repo.top, &["ls-files", "-s"]);
    assert!(index.contains(".checkpoints/store.json"), "{index}");
    // The save changes files that are staged.
    let told = json(&repo.top, &["save"], "store_exclude").unwrap();
    let told = told.as_object().unwrap();
    assert_eq!(told.get("tracked").unwrap().as_bool(), Some(true));
    assert_eq!(told.get("added").unwrap().as_str(), Some("/.checkpoints"));
    assert_eq!(git(&repo.top, &["ls-files", "-s"]), index);

    // It stays wrong until somebody acts, so it is said again.
    let said = ckpt(&repo.top, &["save", "--allow-unchanged"]);
    let command = told.get("untrack_command").unwrap().as_str().unwrap();
    assert!(
        said.contains("warning: Git tracks") && said.contains(command),
        "{said}"
    );
    assert!(!said.contains(ADDED), "{said}");
    let shell = if cfg!(windows) {
        ["powershell", "-Command"]
    } else {
        ["sh", "-c"]
    };
    let (code, out, err) = say(Command::new(shell[0]).args([shell[1], command]));
    assert_eq!(code, 0, "{command}: {out}{err}");
    out_of_reach(&repo.top, &repo.top.join(".checkpoints"));
    let said = ckpt(&repo.top, &["save", "--allow-unchanged"]);
    assert!(!said.contains("warning"), "{said}");
}

#[test]
fn h204_a_save_whose_line_cannot_be_written_succeeds_and_warns() {
    let repo = Repo::unexcluded("gx-refused");
    // Something that is no file is there.
    fs::remove_file(repo.exclude()).unwrap();
    fs::create_dir(repo.exclude()).unwrap();
    let said = ckpt(&repo.top, &["save"]);
    assert!(said.starts_with("saved "), "{said}");
    assert!(
        said.contains("warning: Git may not ignore the store"),
        "{said}"
    );

    // A rule that takes the line back is not passed off as done.
    fs::remove_dir(repo.exclude()).unwrap();
    fs::write(repo.top.join(".gitignore"), "!.checkpoints\n").unwrap();
    let told = json(&repo.top, &["save"], "store_exclude").unwrap();
    let told = told.as_object().unwrap();
    assert_eq!(told.get("added"), Some(&checkpoint_format::JsonValue::Null));
    let why = told.get("error").unwrap().as_str().unwrap();
    assert!(why.contains(".gitignore"), "{why}");
}

#[test]
fn h204_a_later_line_that_takes_the_store_back_is_overruled_once() {
    let repo = Repo::unexcluded("gx-undone");
    let undone = "/.checkpoints\n!.checkpoints\n";
    fs::write(repo.exclude(), undone).unwrap();
    let said = ckpt(&repo.top, &["save"]);
    assert_eq!(said.matches(ADDED).count(), 1, "{said}");
    assert!(!said.contains("warning"), "{said}");
    out_of_reach(&repo.top, &repo.top.join(".checkpoints"));
    ckpt(&repo.top, &["save", "--allow-unchanged"]);
    assert_eq!(
        fs::read_to_string(repo.exclude()).unwrap(),
        format!("{undone}\n/.checkpoints\n")
    );
    // Against a .gitignore no line helps: one is added, not one per save.
    fs::write(repo.top.join(".gitignore"), "*.log\n!.checkpoints\n").unwrap();
    fs::write(repo.exclude(), undone).unwrap();
    for _ in 0..3 {
        let said = ckpt(&repo.top, &["save", "--allow-unchanged"]);
        assert!(said.contains(".gitignore:2:!.checkpoints"), "{said}");
    }
    assert_eq!(
        fs::read_to_string(repo.exclude()).unwrap(),
        format!("{undone}\n/.checkpoints\n")
    );
}

#[cfg(unix)]
#[test]
fn h204_a_read_only_exclude_file_is_said_to_be_one() {
    use std::os::unix::fs::PermissionsExt;
    let repo = Repo::unexcluded("gx-read-only");
    fs::set_permissions(repo.exclude(), fs::Permissions::from_mode(0o444)).unwrap();
    if fs::OpenOptions::new()
        .append(true)
        .open(repo.exclude())
        .is_ok()
    {
        return; // root writes it anyway
    }
    let said = ckpt(&repo.top, &["save"]);
    assert!(said.contains("info/exclude is not writable"), "{said}");
    assert!(!said.contains("os error"), "{said}");
}

/// Git follows a link at `.git`, so its repository is the one to add the line
/// to. A link at `info/exclude` itself leads to a file of somebody else's.
#[cfg(unix)]
#[test]
fn h204_a_linked_repository_is_used_and_a_linked_exclude_file_is_not() {
    use std::os::unix::fs::symlink;
    let repo = Repo::new("gx-linked");
    let real = repo.top.with_file_name("real.git");
    fs::rename(repo.top.join(".git"), &real).unwrap();
    symlink(&real, repo.top.join(".git")).unwrap();
    let said = ckpt(&repo.top, &["init", "--project", "p"]);
    assert_eq!(said.matches(ADDED).count(), 1, "{said}");
    out_of_reach(&repo.top, &repo.top.join(".checkpoints"));

    let other = repo.top.with_file_name("other");
    fs::write(&other, "theirs\n").unwrap();
    fs::remove_file(repo.exclude()).unwrap();
    symlink(&other, repo.exclude()).unwrap();
    let said = ckpt(&repo.top, &["save"]);
    assert!(
        said.contains("warning: Git may not ignore the store"),
        "{said}"
    );
    assert_eq!(fs::read_to_string(&other).unwrap(), "theirs\n");
}
