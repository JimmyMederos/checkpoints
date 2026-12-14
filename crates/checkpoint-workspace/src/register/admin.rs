//! The registration ckpt publishes by hand (design sections 2, 3, 5): a
//! private admin directory P under `<common>/ckpt-staging/<op>`, complete
//! before it is renamed, no-replace, to `<common>/worktrees/<wid>` (A).
//! git never reads P (it is not under `worktrees/`); A is never written in
//! place afterwards, except that ckpt removes its own `locked` file last,
//! by exact content. No `git worktree add`, no `git worktree repair`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::gitio::{self, Answer, Head};

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(test)]
mod sync_tests;
#[cfg(any(test, target_os = "macos"))]
mod worktree_config;
#[cfg(target_os = "macos")]
pub(crate) use darwin::{
    build_private_on_apfs, manifest_on_apfs, publish_on_apfs, write_gitfile_on_apfs,
};

/// Where P lives: `<common>/ckpt-staging/<name>`, named with the
/// operation's staging grammar (`.ckpt-wsnew-<ws>-<op>`,
/// `.ckpt-restore-<ws>-<op>`), the same as its staging container S.
pub(crate) fn private_path(common: &Path, op: &str) -> PathBuf {
    common.join("ckpt-staging").join(op)
}

/// Recompute the private directory from the operation's own identifiers.
pub(crate) fn check_private_path(
    common: &Path,
    prefix: &str,
    workspace: &str,
    op: &str,
    recorded: &str,
) -> Result<(), String> {
    if !workspace.strip_prefix("ws-").is_some_and(is_hex_id) || !is_hex_id(op) {
        return Err("the recorded workspace or operation id is invalid".to_string());
    }
    let expected = private_path(common, &format!("{prefix}{workspace}-{op}"));
    if !common.is_absolute() || Path::new(recorded).as_os_str() != expected.as_os_str() {
        return Err(format!(
            "the recorded private registration path does not match {}",
            expected.display()
        ));
    }
    Ok(())
}

pub(crate) fn is_attempt_id(id: &str) -> bool {
    id.len() == 8 && is_hex_id(id)
}

pub(crate) fn is_hex_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What HEAD of the new registration names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeadSpec {
    Branch(String),
    Detached(String),
}

impl HeadSpec {
    fn text(&self) -> String {
        match self {
            HeadSpec::Branch(b) => format!("ref: refs/heads/{b}\n"),
            HeadSpec::Detached(id) => format!("{id}\n"),
        }
    }

    /// Whether `head` is this.
    pub(crate) fn is(&self, head: &Head) -> bool {
        match (self, head) {
            (HeadSpec::Branch(b), Head::Branch(r)) => *r == format!("refs/heads/{b}"),
            (HeadSpec::Detached(id), Head::Detached(h)) => id == h,
            _ => false,
        }
    }
}

/// What step 1 needs.
pub(crate) struct Build<'a> {
    pub common: &'a Path,
    pub private: &'a Path,
    pub target: &'a Path,
    pub head: HeadSpec,
    pub commit: &'a str,
    pub lock: &'a str,
    /// The invoking worktree's `config.worktree`, copied when
    /// `extensions.worktreeConfig` is on (R2.5).
    pub worktree_config: Option<PathBuf>,
    /// A prepared index (the fast path's, built from the stat of every file
    /// it wrote), written as `P/index`; `None`: `git read-tree` of `commit`
    /// builds it.
    pub index: Option<&'a [u8]>,
}

fn fail(what: &str, path: &Path, e: impl std::fmt::Display) -> String {
    format!("{what} {} failed: {e}", path.display())
}

fn write_file(path: &Path, text: &[u8]) -> Result<(), String> {
    let file = write_file_unsynced(path, text)?;
    file.sync_all().map_err(|e| fail("writing", path, e))
}

/// Create `path` (never replacing anything) holding `text`, not yet synced:
/// the open file, for [`sync_all_of`].
fn write_file_unsynced(path: &Path, text: &[u8]) -> Result<std::fs::File, String> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| fail("creating", path, e))?;
    file.write_all(text).map_err(|e| fail("writing", path, e))?;
    Ok(file)
}

/// Sync every file, all at once: a journaling filesystem commits them
/// together instead of once each. Every one is synced (or this fails)
/// before it returns.
fn sync_all_of(files: Vec<(std::path::PathBuf, std::fs::File)>) -> Result<(), String> {
    let sync = |(path, file): &(std::path::PathBuf, std::fs::File)| {
        file.sync_all().map_err(|e| fail("writing", path, e))
    };
    let Some((last, others)) = files.split_last() else {
        return Ok(());
    };
    std::thread::scope(|scope| {
        let synced: Vec<_> = others
            .iter()
            .map(|f| scope.spawn(move || sync(f)))
            .collect();
        // One on this thread; every result is waited for before any is
        // answered.
        let here = sync(last);
        synced
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("a sync thread panicked".to_string()))
            })
            .chain(std::iter::once(here))
            .collect::<Vec<_>>()
            .into_iter()
            .collect::<Result<(), String>>()
    })
}

/// Flush a directory's entries, best effort (git's own files are not synced
/// either). On Windows `File::open` cannot open a directory (it needs
/// `FILE_FLAG_BACKUP_SEMANTICS`) and NTFS flushes a directory only through a
/// handle with write access to it (`FILE_ADD_FILE`), so the plain open
/// skipped the flush every time (HAZARDS W30).
fn sync_dir(path: &Path) {
    if let Ok(dir) = open_dir_for_sync(path) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(windows))]
fn open_dir_for_sync(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(windows)]
fn open_dir_for_sync(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_ADD_FILE: u32 = 0x0002;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_SHARE_ALL: u32 = 0x7;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    std::fs::OpenOptions::new()
        .access_mode(FILE_ADD_FILE | SYNCHRONIZE)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Remove P whole. P is private: git never reads it, and nothing in it was
/// written by anyone but this operation (section 2).
pub(crate) fn remove_private(common: &Path, private: &Path) -> Result<(), String> {
    use checkpoint_fs::PlatformRootedDir;

    let rel = rel_under(common, private)?;
    let name = rel
        .strip_prefix("ckpt-staging/")
        .filter(|name| !name.is_empty() && !name.contains('/'))
        .ok_or_else(|| {
            format!(
                "{} is outside the private staging directory",
                private.display()
            )
        })?;
    let root = PlatformRootedDir::open(common).map_err(|e| e.message)?;
    if root
        .metadata("ckpt-staging")
        .map_err(|e| e.message)?
        .is_none()
    {
        return Ok(());
    }
    let staging = root
        .open_child_root_no_xdev("ckpt-staging")
        .map_err(|e| e.message)?;
    if staging.metadata(name).map_err(|e| e.message)?.is_none() {
        return Ok(());
    }
    let dir = staging
        .open_child_root_no_xdev(name)
        .map_err(|e| e.message)?;
    crate::reclaim::delete::remove_contents(&dir, &mut |_| {}).map_err(|e| e.message)?;
    // Windows refuses to delete a directory while this process still holds
    // a handle to it without delete sharing; never hold it across.
    drop(dir);
    staging
        .remove_empty_dir_no_xdev(name)
        .map_err(|e| e.message)
}

/// Step 1: P from nothing, created exclusively: anything already at P is
/// refused, never removed (a fresh run's P has a name no one else uses;
/// a rebuild removes an earlier attempt's P itself, through
/// [`remove_private`], before calling this). Its
/// `commondir`, `gitdir`, HEAD, `locked` (`ckpt N`), the filtered
/// `config.worktree`, and `P/index`: the prepared index when there is one
/// (created exclusively in the P just made, and synced like every other
/// file of P), else an index of `commit` built by `git read-tree`
/// (`GIT_INDEX_FILE`), which needs no branch. Either way the index is in P
/// before P is synced, and P is complete when this returns.
pub(crate) fn build_private(b: &Build<'_>) -> Result<(), String> {
    let staging = b.private.parent().expect("P has a parent");
    std::fs::create_dir_all(staging).map_err(|e| fail("creating", staging, e))?;
    std::fs::create_dir(b.private).map_err(|e| fail("creating", b.private, e))?;
    // Written first, then synced together (each before P's directory).
    let mut written = Vec::new();
    let mut write = |name: &str, text: &[u8]| -> Result<(), String> {
        let path = b.private.join(name);
        let file = write_file_unsynced(&path, text)?;
        written.push((path, file));
        Ok(())
    };
    write("commondir", b"../..\n")?;
    write(
        "gitdir",
        format!("{}\n", git_path_text(&b.target.join(".git"))).as_bytes(),
    )?;
    write("HEAD", b.head.text().as_bytes())?;
    write("locked", format!("{}\n", b.lock).as_bytes())?;
    if let Some(bytes) = b.index {
        write("index", bytes)?;
    }
    sync_all_of(written)?;
    if let Some(source) = &b.worktree_config {
        copy_worktree_config(source, &b.private.join("config.worktree"))?;
    }
    if b.index.is_none() {
        gitio::write(
            b.common,
            &[],
            Some(&b.private.join("index")),
            &["read-tree", b.commit],
        )?;
    }
    // P's own entries are durable before it can be published. Its name in
    // `ckpt-staging` need not be: P is private until [`publish`] renames it
    // and syncs both directories, and a P a power loss took before that is
    // built again (every phase before publication restarts without it).
    sync_dir(b.private);
    Ok(())
}

/// The invoking worktree's `config.worktree`, as `git worktree add` copies
/// it: the file, then `core.bare` and `core.worktree` unset in the copy.
fn copy_worktree_config(source: &Path, dest: &Path) -> Result<(), String> {
    let text = match gitio::read_small(source) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(()),
        Err(why) => return Err(why),
    };
    write_file(dest, text.as_bytes())?;
    filter_worktree_config(dest)
}

/// Unset `core.bare` and `core.worktree` in the copied `config.worktree`.
fn filter_worktree_config(dest: &Path) -> Result<(), String> {
    let file = dest.to_string_lossy().into_owned();
    for key in ["core.bare", "core.worktree"] {
        let out = crate::git::run_raw(
            dest.parent().unwrap_or(dest),
            &[],
            &[],
            None,
            None,
            &["config", "--file", &file, "--unset-all", key],
        )
        .map_err(|e| e.reason())?;
        // 5: the key was not set.
        if out.code != 0 && out.code != 5 {
            return Err(format!(
                "filtering {key} out of {} failed: {}",
                dest.display(),
                crate::git::failure_line(&out.stderr)
            ));
        }
    }
    Ok(())
}

/// The private checkout of the slow path (step 2): `GIT_DIR=P
/// GIT_WORK_TREE=<tree> git read-tree -u --reset <commit>`. git applies the
/// repository's conversions and filters; nobody sees the tree; P/index is
/// written through `P/index.lock`, also private. Unless the repository sets
/// `checkout.workers` itself, git writes the files with one worker per
/// logical CPU (`checkout.workers=0`; git keeps checkouts under
/// `checkout.thresholdForParallelism` files sequential): about 2.5 times
/// faster than one worker for a few thousand files on Windows, where every
/// file create is costly.
///
/// `settings` are added to git's configuration for the checkout (on macOS,
/// the destination volume's `core.ignoreCase`, which the caller reads from
/// the tree it holds).
pub(crate) fn checkout(
    common: &Path,
    private: &Path,
    tree: &Path,
    commit: &str,
    settings: &[&str],
) -> Result<(), String> {
    let _ = common;
    let env: [(&str, &OsStr); 2] = [
        ("GIT_DIR", private.as_os_str()),
        ("GIT_WORK_TREE", tree.as_os_str()),
    ];
    // `git config` exits 1 when the key is not set; anything else (set, or
    // an error) leaves git's own setting alone.
    let configured = crate::git::run_raw(
        tree,
        &[],
        &env,
        None,
        None,
        &["config", "--get", "checkout.workers"],
    )
    .map_or(true, |out| out.code != 1);
    let mut settings = settings.to_vec();
    if !configured {
        settings.push("checkout.workers=0");
    }
    if cfg!(target_os = "macos") {
        settings.push("core.splitIndex=false");
    }
    gitio::write_with(
        tree,
        &settings,
        &env,
        None,
        &["read-tree", "-u", "--reset", commit],
    )?;
    Ok(())
}

/// One file of P's manifest: its name and the SHA-256 of its content.
pub(crate) type Manifest = Vec<(String, String)>;

/// P's manifest (R3.2): every entry's name, each file's digest; a
/// directory or anything else in it is named with an empty digest, so an
/// admin directory holding one never matches a manifest of files.
pub(crate) fn manifest(dir: &Path) -> Result<Manifest, String> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| fail("listing", dir, e))? {
        let entry = entry.map_err(|e| fail("listing", dir, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry
            .path()
            .symlink_metadata()
            .map_err(|e| fail("looking at", &entry.path(), e))?;
        let digest = if meta.is_file() {
            let bytes =
                std::fs::read(entry.path()).map_err(|e| fail("reading", &entry.path(), e))?;
            checkpoint_format::canonical::sha256_hex(&bytes)
        } else {
            String::new()
        };
        out.push((name, digest));
    }
    out.sort();
    Ok(out)
}

/// The first `<base>`, `<base>1`, `<base>2`, ... with nothing at
/// `<common>/worktrees/<id>`.
pub(crate) fn free_id(common: &Path, base: &str) -> String {
    let base = if base.is_empty() { "wt" } else { base };
    let taken = |id: &str| std::fs::symlink_metadata(common.join("worktrees").join(id)).is_ok();
    if !taken(base) {
        return base.to_string();
    }
    (1..)
        .map(|n| format!("{base}{n}"))
        .find(|id| !taken(id))
        .expect("an id is free")
}

/// A path as git writes it into `gitdir` files: Git for Windows uses `/`
/// (`E:/src/proj/.git`; `git worktree list` trims only a trailing `/.git`).
/// The readers here compare `Path`s, which take either separator there.
fn git_path_text(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}

/// `path` relative to `common`, as the `/`-separated text a rooted directory
/// takes (on Windows `Path` joins with `\\`, which it refuses). Only plain
/// names: a `..` or a root inside is refused.
fn rel_under(common: &Path, path: &Path) -> Result<String, String> {
    let inside = path
        .strip_prefix(common)
        .map_err(|_| format!("{} is not inside {}", path.display(), common.display()))?;
    let mut names = Vec::new();
    for part in inside.components() {
        match part {
            std::path::Component::Normal(name) => names.push(name.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            _ => {
                return Err(format!(
                    "{} is not a plain path inside {}",
                    path.display(),
                    common.display()
                ))
            }
        }
    }
    Ok(names.join("/"))
}

/// Step 5: P renamed, no-replace, to `<common>/worktrees/<wid>`. `Ok(false)`:
/// that id is taken (the caller chooses the next and tries again).
pub(crate) fn publish(common: &Path, private: &Path, wid: &str) -> Result<bool, String> {
    let worktrees = common.join("worktrees");
    match std::fs::create_dir(&worktrees) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(fail("creating", &worktrees, e)),
    }
    let root = checkpoint_fs::PlatformRootedDir::open(common).map_err(|e| e.message)?;
    let from = rel_under(common, private)?;
    match root.rename_noreplace(&from, &format!("worktrees/{wid}")) {
        Ok(()) => {
            sync_dir(&worktrees);
            if let Some(staging) = private.parent() {
                sync_dir(staging);
            }
            Ok(true)
        }
        Err(_) if std::fs::symlink_metadata(worktrees.join(wid)).is_ok() => Ok(false),
        Err(e) => Err(format!(
            "publishing {} as worktrees/{wid} failed: {}",
            private.display(),
            e.message
        )),
    }
}

/// Is `text` (a `locked` file's content) exactly `lock`, as ckpt writes it
/// (`ckpt <nonce>\n`; git's `worktree lock --reason` writes no newline)?
/// Nothing else is ckpt's: no other whitespace is forgiven.
pub(crate) fn is_lock(text: &str, lock: &str) -> bool {
    text.strip_suffix('\n')
        .map(|t| t.strip_suffix('\r').unwrap_or(t))
        .unwrap_or(text)
        == lock
}

/// What an entry of `<common>/worktrees` is: a directory (`Yes`), anything
/// else (`No`), or a stat that failed (`Unknown`: never taken for "not a
/// directory").
fn entry_is_dir(path: &Path) -> Answer<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Answer::Yes(()),
        Ok(_) => Answer::No,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Answer::No,
        Err(e) => Answer::Unknown(fail("looking at", path, e)),
    }
}

/// Every entry of `<common>/worktrees` whose `locked` is exactly `lock`,
/// whether or not its other files parse (review 2, finding 3). Unknown: the
/// directory, an entry, or an entry's `locked`, cannot be read.
pub(crate) fn find_by_lock(common: &Path, lock: &str) -> Answer<Vec<PathBuf>> {
    let dir = common.join("worktrees");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Answer::Yes(Vec::new()),
        Err(e) => return Answer::Unknown(fail("listing", &dir, e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return Answer::Unknown(fail("listing", &dir, e)),
        };
        match entry_is_dir(&entry.path()) {
            Answer::Yes(()) => {}
            // A non-directory entry has no `locked`: not ours.
            Answer::No => continue,
            Answer::Unknown(why) => return Answer::Unknown(why),
        }
        match gitio::read_small(&entry.path().join("locked")) {
            Ok(Some(text)) if is_lock(&text, lock) => out.push(entry.path()),
            Ok(_) => {}
            Err(why) => return Answer::Unknown(why),
        }
    }
    out.sort();
    Answer::Yes(out)
}

/// Remove `<admin>/locked` when its content is exactly `lock` (step 10, and
/// every release). `Ok(false)`: it carries no such lock (already gone).
pub(crate) fn release_lock(admin: &Path, lock: &str) -> Result<bool, String> {
    let path = admin.join("locked");
    match gitio::read_small(&path)? {
        Some(text) if is_lock(&text, lock) => {}
        _ => return Ok(false),
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(fail("removing", &path, e)),
    }
}

/// The command that removes ckpt's own lock by hand, for when ckpt could
/// not (the only shell command any of this prints).
pub(crate) fn release_lock_command(admin: &Path) -> String {
    format!(
        "rm -- {}",
        crate::restore::git::q(&admin.join("locked").to_string_lossy())
    )
}

/// Is A exactly the P this operation published (R2.1, R3.2): its entries
/// exactly the recorded manifest, every file the recorded bytes?
pub(crate) fn pristine(admin: &Path, recorded: &Manifest) -> Answer<bool> {
    match manifest(admin) {
        Ok(now) => Answer::Yes(&now == recorded),
        Err(why) => Answer::Unknown(why),
    }
}

/// Take a pristine A back: renamed, no-replace, to `private` (atomic: git
/// sees A whole or not at all), then removed there. Only for a run that
/// never placed its tree (the caller's guard, R3.1), with the target absent.
/// `Ok(false)`: A is not pristine (changed since the decision). An A whose
/// bytes cannot be read is an error, never "not pristine".
pub(crate) fn unpublish(
    common: &Path,
    admin: &Path,
    private: &Path,
    recorded: &Manifest,
) -> Result<bool, String> {
    match pristine(admin, recorded) {
        Answer::Yes(true) => {}
        Answer::Yes(false) | Answer::No => return Ok(false),
        Answer::Unknown(why) => return Err(why),
    }
    let root = checkpoint_fs::PlatformRootedDir::open(common).map_err(|e| e.message)?;
    let rel = |p: &Path| rel_under(common, p);
    remove_private(common, private)?;
    if let Some(staging) = private.parent() {
        std::fs::create_dir_all(staging).map_err(|e| fail("creating", staging, e))?;
    }
    root.rename_noreplace(&rel(admin)?, &rel(private)?)
        .map_err(|e| e.message)?;
    sync_dir(&common.join("worktrees"));
    remove_private(common, private)?;
    Ok(true)
}

/// Which worktree has `refs/heads/<branch>` checked out, other than `ours`
/// (R2.3): the main worktree's HEAD and every `worktrees/*/HEAD`, read
/// directly. Yes(path): the one that has it (its admin directory, or the
/// common directory for the main worktree). Unknown: any HEAD that cannot
/// be read.
pub(crate) fn branch_in_use(
    common: &Path,
    branch: &str,
    ours: Option<&Path>,
) -> Answer<Option<PathBuf>> {
    let want = Head::Branch(format!("refs/heads/{branch}"));
    // A bare repository's HEAD is no worktree's (typed boolean: `yes`, `1`
    // are true; an unanswered query stops).
    let bare = match gitio::config_bool(common, "core.bare") {
        Answer::Yes(()) => true,
        Answer::No => false,
        Answer::Unknown(why) => return Answer::Unknown(why),
    };
    if !bare {
        match gitio::read_head(&common.join("HEAD")) {
            Answer::Yes(head) if head == want => return Answer::Yes(Some(common.to_path_buf())),
            Answer::Yes(_) => {}
            Answer::No => {}
            Answer::Unknown(why) => return Answer::Unknown(why),
        }
    }
    let dir = common.join("worktrees");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Answer::Yes(None),
        Err(e) => return Answer::Unknown(fail("listing", &dir, e)),
    };
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    let ours = ours.and_then(canon);
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return Answer::Unknown(fail("listing", &dir, e)),
        };
        let path = entry.path();
        match entry_is_dir(&path) {
            Answer::Yes(()) => {}
            Answer::No => continue,
            Answer::Unknown(why) => return Answer::Unknown(why),
        }
        if ours.is_some() && canon(&path) == ours {
            continue;
        }
        match gitio::read_head(&path.join("HEAD")) {
            Answer::Yes(head) if head == want => return Answer::Yes(Some(path)),
            Answer::Yes(_) | Answer::No => {}
            Answer::Unknown(why) => return Answer::Unknown(why),
        }
    }
    Answer::Yes(None)
}

/// The temporary [`write_gitfile`] writes beside `.git` (a commit tracking
/// it is refused while planning: `create::plan`).
pub(crate) const GITFILE_TEMP: &str = ".git.ckpt-new";

/// `S/tree/.git`: the gitfile naming `<common>/worktrees/<wid>`, written
/// (or rewritten, R2.4) while the tree is still private.
pub(crate) fn write_gitfile(tree: &Path, common: &Path, wid: &str) -> Result<(), String> {
    let path = tree.join(".git");
    let text = format!(
        "gitdir: {}\n",
        git_path_text(&common.join("worktrees").join(wid))
    );
    let temp = tree.join(GITFILE_TEMP);
    let _ = std::fs::remove_file(&temp);
    write_file(&temp, text.as_bytes())?;
    std::fs::rename(&temp, &path).map_err(|e| fail("writing", &path, e))?;
    sync_dir(tree);
    Ok(())
}

/// The admin directory a tree's `.git` gitfile names, exactly as written:
/// a regular file read with a bound, `gitdir: <path>`. `None` otherwise.
pub(crate) fn gitfile_target(tree: &Path) -> Answer<PathBuf> {
    let dotgit = tree.join(".git");
    match std::fs::symlink_metadata(&dotgit) {
        Ok(meta) if meta.is_dir() => return Answer::No,
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Answer::No,
        Err(e) => return Answer::Unknown(fail("looking at", &dotgit, e)),
    }
    match gitio::read_small(&dotgit) {
        Ok(Some(text)) => match text.trim_end_matches(['\n', '\r']).strip_prefix("gitdir: ") {
            Some(path) => Answer::Yes(PathBuf::from(path)),
            None => Answer::No,
        },
        Ok(None) => Answer::No,
        Err(why) => Answer::Unknown(why),
    }
}

/// The back half of the link: `admin`'s `gitdir` names exactly
/// `<target>/.git` (read, never rewritten).
pub(crate) fn names_target(admin: &Path, target: &Path) -> Answer<bool> {
    match gitio::read_small(&admin.join("gitdir")) {
        Ok(Some(text)) => {
            Answer::Yes(Path::new(text.trim_end_matches(['\n', '\r'])) == target.join(".git"))
        }
        Ok(None) => Answer::Yes(false),
        Err(why) => Answer::Unknown(why),
    }
}

/// R2.2's two-way link, for the tree whose `.git` is at `tree` and which
/// is (or is to be) at `target`: `<tree>/.git` names exactly `admin`, and
/// `admin`'s `gitdir` names exactly `<target>/.git`. For a tree at its
/// target, `tree == target`; for a tree still in staging after it may have
/// been public, `tree` is `S/tree` (checked without rewriting either).
pub(crate) fn linked_at(tree: &Path, admin: &Path, target: &Path) -> Answer<bool> {
    let forward = match gitfile_target(tree) {
        Answer::Yes(path) => path == admin,
        Answer::No => false,
        Answer::Unknown(why) => return Answer::Unknown(why),
    };
    match names_target(admin, target) {
        Answer::Yes(back) => Answer::Yes(forward && back),
        other => other,
    }
}

/// R2.2's two-way link for a tree at its target.
pub(crate) fn linked(tree: &Path, admin: &Path) -> Answer<bool> {
    linked_at(tree, admin, tree)
}

/// The marker's line in `<common>/info/exclude` (shared by every worktree),
/// written before the marker exists so `git add -A` never takes it (H159).
pub(crate) fn exclude_marker(common: &Path) -> Result<(), String> {
    let path = common.join("info").join("exclude");
    let current = gitio::read_small(&path)?.unwrap_or_default();
    let marker = crate::registry::MARKER_FILE;
    if current.lines().any(|l| l.trim() == marker) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| fail("creating", parent, e))?;
    }
    use std::io::Write as _;
    let lead = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| {
            f.write_all(format!("{lead}{marker}\n").as_bytes())
                .and_then(|()| f.sync_all())
        })
        .map_err(|e| fail("writing", &path, e))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;

    struct Repo {
        base: PathBuf,
        common: PathBuf,
        head: String,
    }

    fn git_in(dir: &Path, args: &[&str]) -> (i32, String) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    fn repo(label: &str) -> Repo {
        let base = std::env::temp_dir().join(format!("ckpt-admin-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("proj")).unwrap();
        let proj = base.join("proj");
        assert_eq!(git_in(&proj, &["init", "-q", "-b", "main"]).0, 0);
        std::fs::write(proj.join("a.txt"), "a\n").unwrap();
        std::fs::write(proj.join(".gitattributes"), "*.txt eol=crlf\n").unwrap();
        git_in(&proj, &["add", "-A"]);
        git_in(
            &proj,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "a",
            ],
        );
        let head = git_in(&proj, &["rev-parse", "HEAD"]).1.trim().to_string();
        Repo {
            common: std::fs::canonicalize(proj.join(".git")).unwrap(),
            base: std::fs::canonicalize(&base).unwrap(),
            head,
        }
    }

    /// The whole protocol by hand: P, the private checkout, the branch,
    /// the publication, the tree's rename; then git's own commands on it.
    #[test]
    fn a_published_registration_is_one_git_uses_as_its_own() {
        let r = repo("publish");
        let target = r.base.join("ws");
        let private = private_path(&r.common, "op1");
        let lock = "ckpt n1";
        build_private(&Build {
            common: &r.common,
            private: &private,
            target: &target,
            head: HeadSpec::Branch("agent".into()),
            commit: &r.head,
            lock,
            worktree_config: None,
            index: None,
        })
        .unwrap();
        let staging = r.base.join(".ckpt-s");
        std::fs::create_dir_all(staging.join("tree")).unwrap();
        checkout(&r.common, &private, &staging.join("tree"), &r.head, &[]).unwrap();
        assert_eq!(
            std::fs::read(staging.join("tree/a.txt")).unwrap(),
            b"a\r\n",
            "git's own conversion ran"
        );
        let wid = free_id(&r.common, "ws");
        write_gitfile(&staging.join("tree"), &r.common, &wid).unwrap();
        let recorded = manifest(&private).unwrap();
        let (code, _) = git_in(&r.common, &["update-ref", "refs/heads/agent", &r.head, ""]);
        assert_eq!(code, 0);
        assert_eq!(branch_in_use(&r.common, "agent", None), Answer::Yes(None));
        assert!(publish(&r.common, &private, &wid).unwrap());
        let admin = r.common.join("worktrees").join(&wid);
        assert_eq!(
            find_by_lock(&r.common, lock),
            Answer::Yes(vec![admin.clone()])
        );
        assert_eq!(pristine(&admin, &recorded), Answer::Yes(true));
        std::fs::rename(staging.join("tree"), &target).unwrap();
        assert_eq!(linked(&target, &admin), Answer::Yes(true));
        assert_eq!(
            branch_in_use(&r.common, "agent", Some(&admin)),
            Answer::Yes(None)
        );
        assert!(matches!(
            branch_in_use(&r.common, "agent", None),
            Answer::Yes(Some(_))
        ));
        let (code, list) = git_in(&r.base.join("proj"), &["worktree", "list", "--porcelain"]);
        assert_eq!(code, 0);
        assert!(
            list.contains(&format!("worktree {}", target.display())),
            "{list}"
        );
        assert!(list.contains("branch refs/heads/agent"), "{list}");
        assert!(list.contains("locked ckpt n1"), "{list}");
        assert_eq!(
            git_in(&target, &["status", "--porcelain"]),
            (0, String::new())
        );
        // prune keeps it (locked, tree present), and keeps it once it is gone too.
        git_in(&r.base.join("proj"), &["worktree", "prune"]);
        assert!(admin.is_dir());
        assert!(release_lock(&admin, lock).unwrap());
        assert!(!release_lock(&admin, lock).unwrap(), "only once");
        let (code, _) = git_in(
            &r.base.join("proj"),
            &["worktree", "lock", target.to_str().unwrap()],
        );
        assert_eq!(code, 0);
        let (code, _) = git_in(
            &r.base.join("proj"),
            &["worktree", "unlock", target.to_str().unwrap()],
        );
        assert_eq!(code, 0);
        std::fs::write(target.join("new.txt"), "n\n").unwrap();
        git_in(&target, &["add", "new.txt"]);
        let (code, out) = git_in(
            &target,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "n",
            ],
        );
        assert_eq!(code, 0, "{out}");
        let (code, out) = git_in(&r.base.join("proj"), &["fsck", "--no-progress"]);
        assert_eq!(code, 0, "{out}");
        let (code, out) = git_in(
            &r.base.join("proj"),
            &["worktree", "remove", target.to_str().unwrap()],
        );
        assert_eq!(code, 0, "{out}");
        assert!(!admin.exists());
        let _ = std::fs::remove_dir_all(&r.base);
    }

    #[test]
    fn a_registration_is_found_by_its_exact_lock_even_when_incomplete() {
        let r = repo("find");
        let half = r.common.join("worktrees/half");
        std::fs::create_dir_all(&half).unwrap();
        std::fs::write(half.join("locked"), "ckpt n2\n").unwrap();
        std::fs::create_dir_all(r.common.join("worktrees/other")).unwrap();
        std::fs::write(r.common.join("worktrees/other/locked"), "ckpt n22\n").unwrap();
        assert_eq!(
            find_by_lock(&r.common, "ckpt n2"),
            Answer::Yes(vec![half.clone()])
        );
        // Not ours: never released.
        assert!(!release_lock(&r.common.join("worktrees/other"), "ckpt n2").unwrap());
        assert!(r.common.join("worktrees/other/locked").exists());
        let _ = std::fs::remove_dir_all(&r.base);
    }

    #[test]
    fn only_a_pristine_admin_is_taken_back() {
        let r = repo("pristine");
        let target = r.base.join("ws");
        let private = private_path(&r.common, "op2");
        build_private(&Build {
            common: &r.common,
            private: &private,
            target: &target,
            head: HeadSpec::Detached(r.head.clone()),
            commit: &r.head,
            lock: "ckpt n3",
            worktree_config: None,
            index: None,
        })
        .unwrap();
        let recorded = manifest(&private).unwrap();
        assert!(publish(&r.common, &private, "ws").unwrap());
        assert!(!publish(&r.common, &private, "ws").unwrap_or(false));
        let admin = r.common.join("worktrees/ws");
        std::fs::write(admin.join("ORIG_HEAD"), &r.head).unwrap();
        assert_eq!(pristine(&admin, &recorded), Answer::Yes(false));
        assert!(!unpublish(&r.common, &admin, &private, &recorded).unwrap());
        assert!(admin.is_dir(), "a used registration stays");
        std::fs::remove_file(admin.join("ORIG_HEAD")).unwrap();
        assert!(unpublish(&r.common, &admin, &private, &recorded).unwrap());
        assert!(!admin.exists() && !private.exists());
        let _ = std::fs::remove_dir_all(&r.base);
    }

    /// A prepared index is P's index exactly as given, with no `git
    /// read-tree` run first or after; a P an interrupted attempt left (no
    /// index, a stray file) is built again from nothing.
    #[test]
    fn a_prepared_index_is_written_as_is_into_a_p_built_from_nothing() {
        let r = repo("prepared");
        let target = r.base.join("ws");
        let private = private_path(&r.common, "op4");
        // What a kill part way through an earlier build leaves.
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        std::fs::write(private.join("index.ckpt-new"), "torn").unwrap();
        // An index git reads, and not the one `read-tree` of the commit
        // makes: the empty index.
        let empty = r.base.join("empty-index");
        let out = Command::new("git")
            .arg("-C")
            .arg(&r.common)
            .args(["read-tree", "--empty"])
            .env("GIT_INDEX_FILE", &empty)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success());
        let prepared = std::fs::read(&empty).unwrap();
        let build = || {
            build_private(&Build {
                common: &r.common,
                private: &private,
                target: &target,
                head: HeadSpec::Detached(r.head.clone()),
                commit: &r.head,
                lock: "ckpt n4",
                worktree_config: None,
                index: Some(&prepared),
            })
        };
        // Something already at P is refused, never removed: only a rebuild
        // removes an earlier attempt's P, itself, first.
        assert!(build().is_err());
        assert_eq!(
            std::fs::read(private.join("index.ckpt-new")).unwrap(),
            b"torn"
        );
        remove_private(&r.common, &private).unwrap();
        build().unwrap();
        assert_eq!(std::fs::read(private.join("index")).unwrap(), prepared);
        let names: Vec<String> = manifest(&private)
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["HEAD", "commondir", "gitdir", "index", "locked"]);
        let _ = std::fs::remove_dir_all(&r.base);
    }
}
