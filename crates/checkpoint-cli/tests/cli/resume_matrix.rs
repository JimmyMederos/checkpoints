//! The resume matrix shared by `ws_new_matrix.rs` and `ws_restore_matrix.rs`:
//! what an owner may do to a tree while a run is stopped at a crash seam,
//! and the rules every (seam, action) cell must keep whatever ckpt does next.
//!
//! The rules (docs/HAZARDS.md H155):
//! - R1 nothing the owner wrote is lost: their files keep their bytes, their
//!   commits stay on a ref, their staged entries stay staged, their own
//!   `.git` stays;
//! - R2 ckpt never finishes a run on a tree it cannot prove is its own;
//! - R3 there is always a way out: after `--continue` (or a rerun) and then
//!   `--abandon`, no unfinished record is left;
//! - R4 no `ckpt <nonce>` lock outlives the record that names it, and the
//!   next verb that writes removes a ready record's leftover lock;
//! - R5 reads (`ws list`, a reclaim dry run) change nothing and never hang;
//! - R6 every shell command ckpt prints, followed as printed, keeps R1 and
//!   leaves a working worktree working.
//!
//! The cells the contract narrows (H162, H165, H166) carry a `Label` and
//! their own asserted outcome (`check_label`); every other cell keeps every
//! rule, and a run the owner left provable must finish (R3+).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What the owner does between the crash and the next ckpt command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Nothing,
    OwnerFile,
    StageEdit,
    Commit,
    GitInit,
    RmDotGit,
    DeleteTree,
    MoveTree,
    Unlock,
    Relock,
    Prune,
    RmMarker,
    RmStaging,
    HandMade,
    FifoDotGit,
    ReadOnlyGitdir,
    // GAP additions (review-scratch).
    /// `git switch -c owner-side` in the tree: same commit, another ref.
    SwitchBranch,
    /// The tree moved to `<name>-real` and a symlink left at its path.
    SymlinkTree,
    /// Two actions in sequence: a commit, then the tree moved away.
    CommitThenMove,
    /// The owner's `git status` (git may write the index while it looks).
    GitStatus,
    /// An edit inside ckpt's hidden staging `S/tree` while it has no
    /// sentinel, before placement (H165).
    EditStaging,
    /// The placed tree moved back into its staging, `S/tree`, which the
    /// placement rename emptied (design R3.1).
    MoveBackIntoStaging,
    /// `refs/heads/<branch>.lock` left as by a `git update-ref` killed while
    /// it created the branch (H166).
    RefLock,
}

/// A cell whose outcome the contract narrows, asserted exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Label {
    /// H162: a placed tree that lost ckpt's marker is let go of: refused as
    /// not the run's (`<verb>-not-ours`, or a restore's plan refusing the
    /// unmarked target, `ws/restore-target-exists`), everything kept.
    H162,
    /// H165: an edit inside the hidden staging before placement may be
    /// rebuilt over or carried into the tree; the run still finishes.
    H165,
    /// H166: a ref lock on the branch the run creates: refused with the
    /// named reason (`<verb>-branch-locked`, or git's failure to create the
    /// branch), the lock and everything else kept.
    H166,
}

pub const ACTIONS: &[Action] = &[
    Action::Nothing,
    Action::OwnerFile,
    Action::StageEdit,
    Action::Commit,
    Action::GitInit,
    Action::RmDotGit,
    Action::DeleteTree,
    Action::MoveTree,
    Action::Unlock,
    Action::Relock,
    Action::Prune,
    Action::RmMarker,
    Action::RmStaging,
    Action::HandMade,
    Action::FifoDotGit,
    Action::ReadOnlyGitdir,
    Action::SwitchBranch,
    Action::SymlinkTree,
    Action::CommitThenMove,
    Action::GitStatus,
    Action::EditStaging,
    Action::MoveBackIntoStaging,
    Action::RefLock,
];

/// What the owner did, to check afterwards.
#[derive(Debug, Default)]
pub struct Owner {
    /// Files the owner wrote, where they must still be, with their bytes.
    pub files: Vec<(PathBuf, Vec<u8>)>,
    /// A commit the owner made: some ref must still reach it.
    pub commit: Option<String>,
    /// A path the owner staged in `tree`: staged still, while git works there.
    pub staged: Option<(PathBuf, String)>,
    /// A `.git` directory of the owner's own (`git init`): it stays, HEAD and all.
    pub own_git: Option<PathBuf>,
    /// Whether the tree is still provably the run's: when false, a run that
    /// was not ready at the crash must not end ready on it.
    pub provable: bool,
    /// Paths relative to the tree that may appear in it without being
    /// protected by R1 (an H165 edit, rebuilt over or carried along).
    pub loose: Vec<String>,
    /// The contract's narrowing this cell falls under, if any.
    pub label: Option<Label>,
    /// The owner removed a staged tree that may have been public (its
    /// staging carried the sentinel): the run cannot finish.
    pub tree_gone: bool,
    /// The placed tree moved back into its staging: (target, staging tree).
    /// Until ckpt places it again, the owner's files are found there.
    pub moved_back: Option<(PathBuf, PathBuf)>,
}

/// ckpt's staging directories beside `target` (`.ckpt-*`).
fn stagings(target: &Path) -> Vec<PathBuf> {
    let Some(parent) = target.parent() else {
        return Vec::new();
    };
    fs::read_dir(parent)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".ckpt-"))
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// A git runner (each suite's environment: HOME, author).
pub type Git<'a> = &'a dyn Fn(&Path, &[&str]) -> (i32, String);

fn ok(git: Git, dir: &Path, args: &[&str]) -> String {
    let (code, out) = git(dir, args);
    assert_eq!(code, 0, "git {args:?} in {}: {out}", dir.display());
    out
}

/// GAP: a git write the owner tries that git refuses (a stale
/// `index.lock`, say): the action does not apply, the cell is skipped and
/// counted (`skipped_by_git`).
fn try_ok(git: Git, dir: &Path, args: &[&str]) -> Option<String> {
    let (code, out) = git(dir, args);
    if code != 0 {
        eprintln!(
            "SKIP-BY-GIT git {args:?} in {}: {}",
            dir.display(),
            out.lines().next().unwrap_or("")
        );
        return None;
    }
    Some(out)
}

fn git_works(git: Git, tree: &Path) -> bool {
    // Never let git open a FIFO `.git` (it would block).
    fs::symlink_metadata(tree.join(".git")).is_ok_and(|m| m.is_file() || m.is_dir())
        && git(tree, &["rev-parse", "--verify", "-q", "HEAD"]).0 == 0
}

/// `<common>/worktrees/<id>/locked` reasons, by admin directory name.
pub fn locks(common: &Path) -> BTreeMap<String, String> {
    locks_in(common, "worktrees")
}

fn locks_in(common: &Path, dir: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(common.join(dir)) {
        for entry in entries.flatten() {
            if let Ok(reason) = fs::read_to_string(entry.path().join("locked")) {
                out.insert(
                    entry.file_name().to_string_lossy().into_owned(),
                    reason.trim().to_string(),
                );
            }
        }
    }
    out
}

/// Every byte under `<common>/worktrees` and the registry directory: what
/// a read must leave as it was (R5).
pub fn read_state(common: &Path, registry: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, here: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(entries) = fs::read_dir(here) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.is_file() && !rel.ends_with(".lock") {
                out.push((rel, fs::read(&path).unwrap_or_default()));
            }
        }
    }
    let mut out = Vec::new();
    walk(common, &common.join("worktrees"), &mut out);
    walk(common, &common.join("ckpt-staging"), &mut out);
    walk(registry, registry, &mut out);
    out.sort();
    out
}

/// Do `action` to `target` (its staging beside it), or say it does not
/// apply in this state (`None`).
pub fn act(git: Git, action: Action, proj: &Path, target: &Path, branch: &str) -> Option<Owner> {
    let common = proj.join(".git");
    let mut owner = Owner {
        provable: true,
        ..Owner::default()
    };
    let exists = fs::symlink_metadata(target).is_ok();
    match action {
        Action::Nothing => {}
        Action::OwnerFile => {
            if !exists {
                return None;
            }
            owner
                .files
                .push(write(target, "owner/notes.md", "the owner's notes\n"));
        }
        Action::StageEdit => {
            if !git_works(git, target) {
                return None;
            }
            owner
                .files
                .push(write(target, "owner-staged.txt", "staged by the owner\n"));
            try_ok(git, target, &["add", "owner-staged.txt"])?;
            owner.staged = Some((target.to_path_buf(), "owner-staged.txt".to_string()));
        }
        Action::Commit => {
            if !git_works(git, target) {
                return None;
            }
            owner.files.push(write(
                target,
                "owner-commit.txt",
                "committed by the owner\n",
            ));
            try_ok(git, target, &["add", "owner-commit.txt"])?;
            try_ok(git, target, &["commit", "-q", "-m", "owner's commit"])?;
            owner.commit = Some(ok(git, target, &["rev-parse", "HEAD"]).trim().to_string());
            owner.provable = false;
        }
        Action::GitInit => {
            if !exists {
                return None;
            }
            let dotgit = target.join(".git");
            if fs::symlink_metadata(&dotgit).is_ok_and(|m| m.is_dir()) {
                return None;
            }
            let _ = fs::remove_file(&dotgit);
            ok(git, target, &["init", "-q"]);
            owner.own_git = Some(dotgit);
            owner
                .files
                .push(write(target, "owner/repo.txt", "the owner's repository\n"));
            owner.provable = false;
        }
        Action::RmDotGit => {
            let dotgit = target.join(".git");
            if !fs::symlink_metadata(&dotgit).is_ok_and(|m| m.is_file()) {
                return None;
            }
            fs::remove_file(dotgit).unwrap();
        }
        Action::DeleteTree => {
            if !exists {
                return None;
            }
            fs::remove_dir_all(target).unwrap();
        }
        Action::MoveTree => {
            if !exists {
                return None;
            }
            write(target, "owner/moved.md", "moved with the tree\n");
            let away = target.with_file_name(format!(
                "{}-moved",
                target.file_name().unwrap().to_string_lossy()
            ));
            fs::rename(target, &away).unwrap();
            owner.files.push((
                away.join("owner/moved.md"),
                b"moved with the tree\n".to_vec(),
            ));
        }
        Action::Unlock | Action::Relock => {
            let ours: Vec<String> = locks(&common)
                .into_iter()
                .filter(|(_, reason)| reason.starts_with("ckpt "))
                .map(|(admin, _)| admin)
                .collect();
            if ours.is_empty() {
                return None;
            }
            for admin in ours {
                let file = common.join("worktrees").join(admin).join("locked");
                if action == Action::Unlock {
                    fs::remove_file(file).unwrap();
                } else {
                    fs::write(file, "on a disk I unplug\n").unwrap();
                }
            }
            owner.provable = false;
        }
        Action::Prune => {
            ok(git, proj, &["worktree", "prune"]);
        }
        Action::RmMarker => {
            let marker = target.join(".checkpoint-workspace");
            if !marker.is_file() {
                return None;
            }
            fs::remove_file(marker).unwrap();
        }
        Action::RmStaging => {
            let staging = stagings(target);
            if staging.is_empty() {
                return None;
            }
            owner.tree_gone = staging
                .iter()
                .any(|s| s.join("placing").exists() && s.join("tree").exists());
            for dir in staging {
                let _ = Command::new("chmod")
                    .arg("-R")
                    .arg("u+rwx")
                    .arg(&dir)
                    .output();
                fs::remove_dir_all(dir).unwrap();
            }
        }
        Action::FifoDotGit => {
            if !exists {
                return None;
            }
            let dotgit = target.join(".git");
            if fs::symlink_metadata(&dotgit).is_ok_and(|m| m.is_dir()) {
                return None;
            }
            let _ = fs::remove_file(&dotgit);
            let made = Command::new("mkfifo").arg(&dotgit).status().unwrap();
            assert!(made.success());
            owner.provable = false;
        }
        Action::ReadOnlyGitdir => {
            // The gitdir of ckpt's registration made read-only (ckpt only
            // reads it); the owner then stages work in the tree.
            let ours: Vec<PathBuf> = locks(&common)
                .into_iter()
                .filter(|(_, reason)| reason.starts_with("ckpt "))
                .map(|(admin, _)| common.join("worktrees").join(admin).join("gitdir"))
                .filter(|gitdir| gitdir.is_file())
                .collect();
            if ours.is_empty() {
                return None;
            }
            for gitdir in &ours {
                fs::set_permissions(gitdir, std::os::unix::fs::PermissionsExt::from_mode(0o444))
                    .unwrap();
            }
            if git_works(git, target) {
                owner
                    .files
                    .push(write(target, "owner-staged.txt", "staged by the owner\n"));
                try_ok(git, target, &["add", "owner-staged.txt"])?;
                owner.staged = Some((target.to_path_buf(), "owner-staged.txt".to_string()));
            }
        }
        Action::SwitchBranch => {
            if !git_works(git, target) {
                return None;
            }
            try_ok(git, target, &["switch", "-q", "-c", "owner-side"])?;
            owner.provable = false;
        }
        Action::SymlinkTree => {
            if !fs::symlink_metadata(target).is_ok_and(|m| m.is_dir()) {
                return None;
            }
            write(target, "owner/linked.md", "behind a symlink\n");
            let real = target.with_file_name(format!(
                "{}-real",
                target.file_name().unwrap().to_string_lossy()
            ));
            fs::rename(target, &real).unwrap();
            std::os::unix::fs::symlink(&real, target).unwrap();
            owner
                .files
                .push((real.join("owner/linked.md"), b"behind a symlink\n".to_vec()));
            owner.provable = false;
        }
        Action::CommitThenMove => {
            if !git_works(git, target) {
                return None;
            }
            write(target, "owner-commit.txt", "committed by the owner\n");
            try_ok(git, target, &["add", "owner-commit.txt"])?;
            try_ok(git, target, &["commit", "-q", "-m", "owner's commit"])?;
            owner.commit = Some(ok(git, target, &["rev-parse", "HEAD"]).trim().to_string());
            let away = target.with_file_name(format!(
                "{}-moved",
                target.file_name().unwrap().to_string_lossy()
            ));
            fs::rename(target, &away).unwrap();
            owner.files.push((
                away.join("owner-commit.txt"),
                b"committed by the owner\n".to_vec(),
            ));
            owner.provable = false;
        }
        Action::GitStatus => {
            if !git_works(git, target) {
                return None;
            }
            try_ok(git, target, &["status", "--porcelain"])?;
        }
        Action::EditStaging => {
            let tree = stagings(target)
                .into_iter()
                .find(|s| !s.join("placing").exists() && s.join("tree").is_dir())?
                .join("tree");
            let _ = Command::new("chmod").arg("u+rwx").arg(&tree).output();
            write(&tree, "owner-in-staging.txt", "edited inside the staging\n");
            owner.loose.push("owner-in-staging.txt".to_string());
            owner.label = Some(Label::H165);
        }
        Action::MoveBackIntoStaging => {
            if !fs::symlink_metadata(target).is_ok_and(|m| m.is_dir()) {
                return None;
            }
            let staging = stagings(target)
                .into_iter()
                .find(|s| !s.join("tree").exists())?;
            owner.files.push(write(
                target,
                "owner/moved-back.md",
                "moved back and forth\n",
            ));
            fs::rename(target, staging.join("tree")).unwrap();
            owner.moved_back = Some((target.to_path_buf(), staging.join("tree")));
        }
        Action::RefLock => {
            let has_branch = git(
                proj,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/{branch}"),
                ],
            )
            .0 == 0;
            if has_branch {
                return None;
            }
            let lock = common.join("refs/heads").join(format!("{branch}.lock"));
            fs::create_dir_all(lock.parent().unwrap()).unwrap();
            fs::write(&lock, "").unwrap();
            owner.files.push((lock, Vec::new()));
            owner.label = Some(Label::H166);
        }
        Action::HandMade => {
            if exists {
                return None;
            }
            let t = target.to_str().unwrap();
            let has_branch = git(
                proj,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/{branch}"),
                ],
            )
            .0 == 0;
            // git refuses a path its registration names (ckpt's published
            // one, locked): the action does not apply then.
            if has_branch {
                try_ok(git, proj, &["worktree", "add", "-q", "--detach", t, "HEAD"])?;
            } else {
                try_ok(
                    git,
                    proj,
                    &["worktree", "add", "-q", "-b", branch, t, "HEAD"],
                )?;
            }
            owner
                .files
                .push(write(target, "owner/handmade.md", "the owner's worktree\n"));
            owner.provable = false;
        }
    }
    Some(owner)
}

fn write(root: &Path, rel: &str, body: &str) -> (PathBuf, Vec<u8>) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, body).unwrap();
    (path, body.as_bytes().to_vec())
}

/// R1: everything the owner wrote is where they left it.
pub fn owner_kept(git: Git, proj: &Path, owner: &Owner, cell: &str) -> Vec<String> {
    let mut broken = Vec::new();
    for (path, bytes) in &owner.files {
        let moved = owner.moved_back.as_ref().and_then(|(from, to)| {
            let rel = path.strip_prefix(from).ok()?;
            Some(to.join(rel))
        });
        let path = match moved {
            Some(there) if !path.exists() && there.exists() => there,
            _ => path.clone(),
        };
        let path = &path;
        match fs::read(path) {
            Ok(now) if &now == bytes => {}
            Ok(_) => broken.push(format!("{cell}: R1 {} changed", path.display())),
            Err(_) => broken.push(format!("{cell}: R1 {} is gone", path.display())),
        }
    }
    if let Some(commit) = &owner.commit {
        let (_, holders) = git(
            proj,
            &["for-each-ref", "--contains", commit, "--format=%(refname)"],
        );
        if holders.trim().is_empty() {
            broken.push(format!(
                "{cell}: R1 the owner's commit {commit} is on no ref"
            ));
        }
    }
    if let Some((tree, path)) = &owner.staged {
        if git_works(git, tree) {
            let (_, cached) = git(tree, &["diff", "--cached", "--name-only"]);
            if !cached.lines().any(|l| l == path) {
                broken.push(format!(
                    "{cell}: R1 {path} is no longer staged in {}",
                    tree.display()
                ));
            }
        } else if tree.exists() {
            broken.push(format!(
                "{cell}: R1 git no longer works in {}, where {path} was staged",
                tree.display()
            ));
        }
    }
    if let Some(dotgit) = &owner.own_git {
        if !dotgit.join("HEAD").is_file() {
            broken.push(format!(
                "{cell}: R1 the owner's {} is gone",
                dotgit.display()
            ));
        }
    }
    broken
}

/// The shell commands in backticks that name a path (`rm -- '/x'`,
/// `git -C '/p' …`), as printed. Mentions such as `git worktree add` name
/// none and are not commands to follow.
pub fn printed_commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else {
            break;
        };
        let span = after[..close].trim();
        rest = &after[close + 1..];
        let head = span.split_whitespace().next().unwrap_or("");
        let names_a_path = span.contains('/');
        if names_a_path && matches!(head, "rm" | "rmdir" | "mv" | "git" | "[" | "cp") {
            out.push(span.to_string());
        }
    }
    out
}

/// GAP (review-scratch): the strings of every JSON `"commands": [...]`
/// array in `text`, which `printed_commands` (backticks only) never sees.
pub fn json_commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("\"commands\"") {
        rest = &rest[at + 10..];
        let body = rest.trim_start().trim_start_matches(':').trim_start();
        if !body.starts_with('[') {
            continue;
        }
        let mut chars = body[1..].chars();
        let mut cur: Option<String> = None;
        while let Some(c) = chars.next() {
            if let Some(s) = cur.as_mut() {
                match c {
                    '\\' => match chars.next() {
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some(o) => s.push(o),
                        None => break,
                    },
                    '"' => out.push(cur.take().unwrap()),
                    o => s.push(o),
                }
            } else if c == ']' {
                break;
            } else if c == '"' {
                cur = Some(String::new());
            }
        }
    }
    out
}

/// GAP (review-scratch): the `ckpt ...` commands printed in backticks
/// that an owner would run as printed (no `<placeholder>`), minus the ones
/// whose point is to delete (`reclaim`).
pub fn printed_ckpt_commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else {
            break;
        };
        let span = after[..close].trim();
        rest = &after[close + 1..];
        if span.starts_with("ckpt ws ")
            && !span.contains('<')
            && !span.contains(" reclaim ")
            && span.split_whitespace().count() >= 4
        {
            out.push(span.to_string());
        }
    }
    out
}

/// R6: follow each printed command as printed (the owner did), from the
/// project; return what broke.
pub fn follow(
    git: Git,
    proj: &Path,
    tree: &Path,
    owner: &Owner,
    said: &[String],
    cell: &str,
) -> Vec<String> {
    let mut commands: Vec<String> = said.iter().flat_map(|s| printed_commands(s)).collect();
    // GAP: commands ckpt prints in JSON `commands` arrays are followed too.
    commands.extend(said.iter().flat_map(|s| json_commands(s)));
    commands.sort();
    commands.dedup();
    if commands.is_empty() {
        return Vec::new();
    }
    let worked = git_works(git, tree);
    let head = worked.then(|| git(tree, &["rev-parse", "HEAD"]).1);
    let index = worked.then(|| git(tree, &["ls-files", "-s"]).1);
    for command in &commands {
        eprintln!("{cell}: following `{command}`");
        let _ = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(proj)
            .output();
    }
    let mut broken = owner_kept(git, proj, owner, cell);
    for b in &mut broken {
        b.push_str(&format!(" (after following {commands:?})"));
    }
    if worked {
        if !git_works(git, tree) {
            broken.push(format!(
                "{cell}: R6 following {commands:?} broke git in {}",
                tree.display()
            ));
        } else if Some(git(tree, &["rev-parse", "HEAD"]).1) != head
            || Some(git(tree, &["ls-files", "-s"]).1) != index
        {
            broken.push(format!(
                "{cell}: R6 following {commands:?} changed HEAD or the index of {}",
                tree.display()
            ));
        }
    }
    broken
}

/// Run `command` (a prepared ckpt), killed and failed after `limit` (R5:
/// never hang).
pub fn bounded(mut command: Command, limit: std::time::Duration) -> (i32, String) {
    use std::io::Read;
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut t = Vec::new();
        let _ = out_pipe.read_to_end(&mut t);
        t
    });
    let err = std::thread::spawn(move || {
        let mut t = Vec::new();
        let _ = err_pipe.read_to_end(&mut t);
        t
    });
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return (-9, format!("HUNG: killed after {limit:?}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.join().unwrap_or_default()),
        String::from_utf8_lossy(&err.join().unwrap_or_default())
    );
    (status.code().unwrap_or(-1), text)
}

/// R4: `ckpt <nonce>` locks left in `<common>/worktrees`, or in a private
/// admin directory under `<common>/ckpt-staging`.
pub fn ckpt_locks(common: &Path) -> Vec<String> {
    let staged = locks_in(common, "ckpt-staging")
        .into_iter()
        .map(|(admin, reason)| (format!("ckpt-staging/{admin}"), reason));
    locks(common)
        .into_iter()
        .chain(staged)
        .filter(|(_, reason)| reason.starts_with("ckpt "))
        .map(|(admin, reason)| format!("{admin}: {reason}"))
        .collect()
}

/// The `[ws/...]` code a refusal names, if any.
pub fn code_word(said: &str) -> String {
    said.find("[ws/")
        .and_then(|at| {
            said[at + 1..]
                .find(']')
                .map(|end| said[at + 1..at + 1 + end].to_string())
        })
        .unwrap_or_default()
}

/// The outcome a labelled cell must have (`verb` is `ws/new` or
/// `ws/restore`; `code`/`said` are the first `--continue` or rerun).
pub fn check_label(label: Label, verb: &str, code: i32, said: &str, cell: &str) -> Vec<String> {
    let word = code_word(said);
    let fine = match label {
        Label::H165 => code == 0,
        Label::H162 => {
            code != 0
                && (word == format!("{verb}-not-ours") || word == format!("{verb}-target-exists"))
        }
        Label::H166 => {
            code != 0
                && (word == format!("{verb}-branch-locked") || word == format!("{verb}-git-failed"))
        }
    };
    if fine {
        Vec::new()
    } else {
        vec![format!(
            "{cell}: {label:?} expected its own outcome, got {code} [{word}]: {}",
            said.lines().last().unwrap_or("")
        )]
    }
}

/// GAP R7 (review-scratch): a workspace ckpt recorded as ready and attached
/// is what git says it is: git works in it, HEAD is the planned ref and
/// commit (unless the owner moved it), the index differs from HEAD only by
/// what the owner staged, and `git status` lists only what was there
/// before (`baseline`, paths) or what the owner wrote.
#[allow(clippy::too_many_arguments)]
pub fn git_truth(
    git: Git,
    tree: &Path,
    owner: &Owner,
    want_ref: Option<&str>,
    want_head: &str,
    head_may_move: bool,
    baseline: &[String],
    cell: &str,
) -> Vec<String> {
    let mut broken = Vec::new();
    if !git_works(git, tree) {
        return vec![format!(
            "{cell}: R7 ready and attached, but git does not work in {}",
            tree.display()
        )];
    }
    let real = fs::canonicalize(tree).unwrap_or_else(|_| tree.to_path_buf());
    let mine: Vec<String> = owner
        .files
        .iter()
        .filter_map(|(p, _)| {
            let p = fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            p.strip_prefix(&real)
                .ok()
                .map(|r| r.to_string_lossy().into_owned())
        })
        .chain(owner.loose.iter().cloned())
        .collect();
    let ours = |path: &str| {
        mine.iter()
            .any(|m| m == path || m.starts_with(&format!("{path}/")))
            || baseline.iter().any(|b| b == path)
    };
    if !head_may_move {
        let (_, sym) = git(tree, &["symbolic-ref", "-q", "HEAD"]);
        let (_, head) = git(tree, &["rev-parse", "HEAD"]);
        let sym = sym.trim();
        if want_ref.is_some_and(|w| w != sym) || (want_ref.is_none() && !sym.is_empty()) {
            broken.push(format!(
                "{cell}: R7 ready on {sym:?}, the record says {want_ref:?}"
            ));
        }
        if head.trim() != want_head {
            broken.push(format!(
                "{cell}: R7 ready at {}, the record says {want_head}",
                head.trim()
            ));
        }
    }
    let (_, cached) = git(tree, &["diff", "--cached", "--name-status", "HEAD"]);
    let wrong: Vec<&str> = cached
        .lines()
        .filter(|l| {
            let path = l.split('\t').nth(1).unwrap_or("");
            !mine.iter().any(|m| m == path)
        })
        .collect();
    if !wrong.is_empty() {
        broken.push(format!(
            "{cell}: R7 the index of the ready tree differs from HEAD by what the owner did not \
             stage: {} entries, first {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(3)]
        ));
    }
    let (_, status) = git(tree, &["status", "--porcelain", "--untracked-files=all"]);
    let extra: Vec<&str> = status
        .lines()
        .filter(|l| l.len() > 3 && !ours(l[3..].trim_matches('"')))
        .collect();
    if !extra.is_empty() {
        broken.push(format!(
            "{cell}: R7 `git status` of the ready tree lists {} path(s) nobody changed, first {:?}",
            extra.len(),
            &extra[..extra.len().min(3)]
        ));
    }
    broken
}

/// The owner's files under `tree`, as paths relative to it.
pub fn owner_paths(owner: &Owner, tree: &Path) -> Vec<String> {
    owner
        .files
        .iter()
        .filter_map(|(p, _)| p.strip_prefix(tree).ok())
        .map(|r| r.to_string_lossy().into_owned())
        .chain(owner.loose.iter().cloned())
        .collect()
}

/// `git status --porcelain` paths (untracked files listed one by one).
pub fn status_paths(git: Git, tree: &Path) -> Vec<String> {
    git(tree, &["status", "--porcelain", "--untracked-files=all"])
        .1
        .lines()
        .filter(|l| l.len() > 3)
        .map(|l| l[3..].trim_matches('"').to_string())
        .collect()
}

/// After this action the run is still provably the run's and nothing the
/// owner did stands in its way: the run must finish (R3+). A labelled cell
/// is judged by `check_label` instead.
pub fn should_finish(action: Action, owner: &Owner) -> bool {
    owner.label.is_none()
        && !owner.tree_gone
        && matches!(
            action,
            Action::Nothing
                | Action::OwnerFile
                | Action::StageEdit
                | Action::RmMarker
                | Action::Prune
                | Action::RmStaging
                | Action::GitStatus
                | Action::MoveBackIntoStaging
        )
}

/// GAP R6+: every `ckpt ...` command printed in backticks (no placeholder,
/// no reclaim), followed as printed: none is a usage error or hangs.
pub fn follow_ckpt(
    run: &dyn Fn(&[&str]) -> (i32, String),
    said: &[String],
    cell: &str,
) -> Vec<String> {
    let mut commands: Vec<String> = said.iter().flat_map(|s| printed_ckpt_commands(s)).collect();
    commands.sort();
    commands.dedup();
    let mut broken = Vec::new();
    for command in &commands {
        let words: Vec<&str> = command.split_whitespace().skip(1).collect();
        let (code, out) = run(&words);
        eprintln!("{cell}: following `{command}`: {code}");
        if code == -9 {
            broken.push(format!("{cell}: R6+ following `{command}` hung"));
        } else if out.contains("[cli/") {
            broken.push(format!(
                "{cell}: R6+ the printed `{command}` is not a command ckpt takes: {}",
                out.lines().next().unwrap_or("")
            ));
        }
    }
    broken
}
