//! Opening a repository from a held work-tree handle: locating the git
//! directory, validating the repository format, and every refusal that is
//! decided by the shape of the repository rather than by one question.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use checkpoint_fs::backend::EntryKind;
use checkpoint_fs::{HandleIdentity, PlatformRootedDir};

use crate::budget::{Budget, Limits};
use crate::config::{self, Config, ConfigOrigin};
use crate::error::{ct, CannotTell, Reason, Result};
use crate::fsio::{check_component, Dir};
use crate::hash::Oid;
use crate::odb::Odb;
use crate::refs::{valid_refname, Head, Raw, Refs};

/// How the repository is attached to the work tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoKind {
    /// `.git` is a directory inside the work tree.
    Standalone,
    /// `.git` is a file naming `<main>/.git/worktrees/<id>` (`git worktree add`).
    Linked,
    /// `.git` is a file naming a git directory elsewhere that points back
    /// through `core.worktree` (submodules, `--separate-git-dir`).
    SeparateGitDir,
}

/// Where everything is. Text is as written in the repository; identities are
/// the (device, inode) of the handles actually opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub kind: RepoKind,
    pub linked: bool,
    /// The registry id of a linked worktree.
    pub worktree_id: Option<String>,
    /// `.git` for a standalone repository, else the `gitdir:` text.
    pub git_dir_text: String,
    /// The common directory (where objects, refs and config live).
    pub common_dir_text: String,
    pub work_tree: HandleIdentity,
    pub git_dir: HandleIdentity,
    pub common_dir: HandleIdentity,
    /// `shallow` exists (history questions are refused).
    pub shallow: bool,
}

type ParentCache = HashMap<
    Oid,
    (
        Rc<crate::retained::Charged<Vec<Oid>>>,
        crate::budget::Reservation,
    ),
>;

/// The open repository. Holds directory handles and caches of immutable
/// object data; mutable repository state (refs, index, work tree) is read
/// afresh by each call.
pub struct GitRepo {
    pub(crate) limits: Limits,
    account: Arc<crate::budget::MemoryAccount>,
    pub(crate) work: Dir,
    pub(crate) git_dir: Dir,
    pub(crate) common: Dir,
    pub(crate) odb: Odb,
    pub(crate) location: crate::Retained<Location>,
    pub(crate) config: Config,
    pub(crate) filemode: bool,
    pub(crate) symlinks: bool,
    pub(crate) parents: RefCell<ParentCache>,
}

/// The extensions this reader knows, and why each is safe to read through.
///
/// - `worktreeConfig`: a second config file is layered on top; we read it.
/// - `noop`: git's own do-nothing marker.
/// - `preciousObjects`: only changes what `gc` may prune.
/// - `objectFormat = sha1`: the only hash we read (`sha256` is its own refusal).
/// - `refStorage = files`: the only ref store we read (`reftable` is its own refusal).
/// - `relativeWorktrees`: worktree link files hold relative paths; resolved
///   relative to the file's directory, which the resolver does.
const KNOWN_EXTENSIONS: &[&str] = &[
    "worktreeconfig",
    "noop",
    "preciousobjects",
    "objectformat",
    "refstorage",
    "relativeworktrees",
];

fn is_absolute_text(t: &str) -> bool {
    Path::new(t).is_absolute()
}

/// Resolve a path written inside a git directory. Relative paths are walked
/// handle by handle from `base` (no-follow); absolute paths are the one
/// ambient acquisition.
pub(crate) fn resolve_text(base: &Dir, text: &str, what: &str) -> Result<Dir> {
    let bad = |why: &str| CannotTell::new(Reason::BadGitFile, format!("{what}: {why}"));
    if text.is_empty() || text.contains('\0') {
        return Err(bad("an empty or NUL-containing path"));
    }
    if is_absolute_text(text) {
        return Dir::open_root(Path::new(text));
    }
    let mut cur = base.reopen()?;
    let mut steps = 0;
    for c in text.split('/') {
        steps += 1;
        if steps > 256 {
            return Err(bad("too many path components"));
        }
        match c {
            "" | "." => {}
            name => {
                cur = cur
                    .sub(name)?
                    .ok_or_else(|| bad(&format!("{text:?} does not exist")))?;
            }
        }
    }
    Ok(cur)
}

fn parse_gitfile(bytes: &[u8], output: &mut crate::retained::Output) -> Result<String> {
    let bad = |why: &str| CannotTell::new(Reason::BadGitFile, format!(".git file: {why}"));
    let s = std::str::from_utf8(bytes).map_err(|_| bad("not UTF-8"))?;
    let line = s.split('\n').next().unwrap_or("");
    let rest = line
        .strip_prefix("gitdir:")
        .ok_or_else(|| bad("does not start with `gitdir:`"))?;
    let path = rest.trim();
    if path.is_empty() {
        return Err(bad("names no directory"));
    }
    output.string(path)
}

#[cfg(windows)]
fn windows_common_path(git_dir_text: &str) -> Result<&Path> {
    let path = Path::new(git_dir_text.trim_end_matches('/'));
    if !path.is_absolute()
        || git_dir_text
            .split(['/', '\\'])
            .any(|p| matches!(p, "." | ".."))
    {
        return ct(
            Reason::Worktree,
            "relative commondir needs an absolute registry path without dot components",
        );
    }
    path.parent()
        .and_then(Path::parent)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| {
            CannotTell::new(
                Reason::Worktree,
                "the registry path has no absolute common directory",
            )
        })
}

/// Open a common directory and prove that its no-follow registry entry is
/// the git directory we already hold. No repository data is read before this
/// proof and the caller's work-tree backlink check.
fn linked_common_dir(
    git_dir: &Dir,
    git_dir_text: &str,
    text: &str,
    git_id: HandleIdentity,
    output: &mut crate::retained::Output,
) -> Result<(Dir, String, String)> {
    let path = git_dir_text.trim_end_matches('/');
    let Some((registry, id)) = path.rsplit_once('/') else {
        return ct(Reason::Worktree, "gitdir is not <common>/worktrees/<id>");
    };
    let Some(prefix) = registry
        .strip_suffix("/worktrees")
        .or_else(|| (registry == "worktrees").then_some(""))
    else {
        return ct(Reason::Worktree, "gitdir is not <common>/worktrees/<id>");
    };
    check_component(id)?;
    let id = output.string(id)?;
    #[cfg(windows)]
    let (common, common_text) = if text == "../.." {
        // Windows intentionally forbids `..` in component opens. For Git's
        // generated spelling, acquire the named common root using the same
        // ambient authority as an absolute commondir. The registry identity
        // proof below is mandatory: the pathname may have been substituted.
        let common_path = windows_common_path(git_dir_text)?;
        (
            Dir::open_root(common_path)?,
            output.string(
                common_path
                    .to_str()
                    .ok_or_else(|| CannotTell::new(Reason::Worktree, "non-UTF-8 common path"))?,
            )?,
        )
    } else {
        (
            resolve_text(git_dir, text, "commondir")?,
            output.string(prefix)?,
        )
    };
    #[cfg(not(windows))]
    let (common, common_text) = (
        resolve_text(git_dir, text, "commondir")?,
        output.string(prefix)?,
    );

    let reg = common
        .sub("worktrees")?
        .and_then(|w| w.sub(&id).transpose())
        .transpose()?;
    match reg {
        Some(r) if r.identity()? == git_id => {}
        _ => {
            return ct(
                Reason::Worktree,
                format!("worktrees/{id} in the common dir is not the git directory named by .git"),
            )
        }
    }
    Ok((common, id, common_text))
}

#[cfg(all(test, windows))]
#[path = "../tests/unit/linked_common.rs"]
mod linked_common_tests;

impl GitRepo {
    /// Open the repository whose work tree is `tree`.
    ///
    /// Reads only: `.git`, `HEAD`, the config, and the shape of the object
    /// store and ref store. Refuses repositories it does not fully understand
    /// (see [`Reason`]).
    pub fn open(tree: &PlatformRootedDir, limits: Limits) -> Result<GitRepo> {
        Self::open_inner(tree, limits, false)
    }

    /// [`GitRepo::open`], also reading objects from the stores
    /// `objects/info/alternates` names (absolute paths only, nested as deep
    /// as git follows them) instead of refusing the repository.
    /// Every object read is still verified against its id.
    pub fn open_following_alternates(tree: &PlatformRootedDir, limits: Limits) -> Result<GitRepo> {
        Self::open_inner(tree, limits, true)
    }

    fn open_inner(
        tree: &PlatformRootedDir,
        limits: Limits,
        follow_alternates: bool,
    ) -> Result<GitRepo> {
        let budget = Budget::new(&limits);
        let mut location_memory = budget.output();
        let work = Dir::from_tree(tree)?;
        let work_id = work.identity()?;

        // 1. .git
        let dot = work
            .meta(".git")?
            .ok_or_else(|| CannotTell::new(Reason::NotARepository, "the tree has no .git"))?;
        let (git_dir, kind, git_dir_text, gitfile) = match dot.kind {
            EntryKind::Dir => {
                let d = work
                    .sub(".git")?
                    .ok_or_else(|| CannotTell::new(Reason::NotARepository, ".git vanished"))?;
                (
                    d,
                    RepoKind::Standalone,
                    location_memory.string(".git")?,
                    false,
                )
            }
            EntryKind::File => {
                let b = work
                    .read(".git", 4096, &budget)?
                    .ok_or_else(|| CannotTell::new(Reason::NotARepository, ".git vanished"))?;
                let text = parse_gitfile(&b, &mut location_memory)?;
                let d = resolve_text(&work, &text, ".git file")?;
                (d, RepoKind::SeparateGitDir, text, true)
            }
            other => return ct(Reason::Layout, format!(".git is a {}", other.describe())),
        };
        let git_id = git_dir.identity()?;

        // 2. common dir (linked worktree)
        let mut kind = kind;
        let (common, worktree_id, common_text) = match git_dir.read("commondir", 4096, &budget)? {
            None => (
                git_dir.reopen()?,
                None,
                location_memory.string(&git_dir_text)?,
            ),
            Some(b) => {
                if !gitfile {
                    return ct(
                        Reason::Worktree,
                        "a .git directory that has a commondir file",
                    );
                }
                let text = std::str::from_utf8(&b)
                    .map_err(|_| CannotTell::new(Reason::Worktree, "commondir is not UTF-8"))?
                    .trim_end_matches(['\n', '\r']);
                // The registry entry must be in the common dir under the
                // same id, and name this very git directory.
                let (common, id, resolved_common_text) =
                    linked_common_dir(&git_dir, &git_dir_text, text, git_id, &mut location_memory)?;
                // And the registry entry must point back at this work tree.
                let back = git_dir.read("gitdir", 4096, &budget)?.ok_or_else(|| {
                    CannotTell::new(Reason::Worktree, "the registry entry has no gitdir file")
                })?;
                let back = std::str::from_utf8(&back)
                    .map_err(|_| CannotTell::new(Reason::Worktree, "gitdir is not UTF-8"))?
                    .trim_end_matches(['\n', '\r']);
                let Some(wt_text) = back.strip_suffix("/.git") else {
                    return ct(Reason::Worktree, "gitdir does not end in /.git");
                };
                let wt = resolve_text(&git_dir, wt_text, "gitdir")?;
                if wt.identity()? != work_id {
                    return ct(
                        Reason::Worktree,
                        "the registry entry points at a different work tree",
                    );
                }
                kind = RepoKind::Linked;
                (common, Some(id), resolved_common_text)
            }
        };
        let common_id = common.identity()?;
        let linked = kind == RepoKind::Linked;

        // 3. config (common, then per-worktree)
        let cfg_bytes = common.read("config", 8 << 20, &budget)?;
        let mut entries = config::parse(
            cfg_bytes.as_deref().unwrap_or(&[]),
            ConfigOrigin::Common,
            &budget,
        )?;
        let version = {
            let tmp = Config::from_entries(entries.clone());
            match tmp.get("core", None, "repositoryformatversion") {
                None => 0,
                Some(e) => e
                    .value
                    .as_deref()
                    .and_then(|v| v.trim().parse::<i64>().ok())
                    .ok_or_else(|| {
                        CannotTell::new(Reason::ConfigValue, "core.repositoryformatversion")
                    })?,
            }
        };
        if !(0..=1).contains(&version) {
            return ct(
                Reason::UnknownFormatVersion,
                format!("core.repositoryformatversion = {version}"),
            );
        }
        let common_cfg = Config::from_entries(entries.clone());
        check_extensions(&common_cfg)?;
        if common_cfg
            .get_bool("extensions", None, "worktreeconfig")?
            .unwrap_or(false)
        {
            if let Some(b) = git_dir.read("config.worktree", 8 << 20, &budget)? {
                let extra = config::parse(&b, ConfigOrigin::Worktree, &budget)?;
                entries = config::merge(&entries, &extra, &budget)?;
            }
        }
        let cfg = Config::from_entries(entries);
        check_extensions(&cfg)?;
        if cfg.get_bool("core", None, "bare")?.unwrap_or(false) {
            return ct(Reason::BareRepository, "core.bare is true");
        }
        for e in cfg.entries() {
            if e.section == "remote" && matches!(e.key.as_str(), "promisor" | "partialclonefilter")
            {
                return ct(Reason::PartialClone, format!("{} is set", e.full_key()));
            }
        }
        let filemode = cfg.get_bool("core", None, "filemode")?.unwrap_or(true);
        let symlinks = cfg.get_bool("core", None, "symlinks")?.unwrap_or(true);

        // 4. the work tree this git dir claims must be the held one
        if let Some(e) = cfg.get("core", None, "worktree") {
            let text = e.value.as_deref().unwrap_or("");
            let wt = resolve_text(&git_dir, text, "core.worktree")?;
            if wt.identity()? != work_id {
                return ct(
                    Reason::ConfigValue,
                    "core.worktree names a different directory than the held tree",
                );
            }
        }

        // 5. shape of the stores
        if common.meta("reftable")?.is_some() {
            return ct(Reason::Reftable, "the repository has a reftable directory");
        }
        if common.meta("info/grafts")?.is_some() {
            return ct(Reason::Grafts, "info/grafts exists");
        }
        let shallow = common.meta("shallow")?.is_some();
        let Some(objects) = common.sub("objects")? else {
            return ct(Reason::NotARepository, "the git directory has no objects/");
        };
        let mut odb = Odb::new(objects);
        odb.check_shape(follow_alternates, &budget)?;

        let repo = GitRepo {
            limits,
            account: budget.account(),
            work,
            git_dir,
            common,
            odb,
            location: location_memory.finish(Location {
                kind,
                linked,
                worktree_id,
                git_dir_text,
                common_dir_text: common_text,
                work_tree: work_id,
                git_dir: git_id,
                common_dir: common_id,
                shallow,
            }),
            config: cfg,
            filemode,
            symlinks,
            parents: RefCell::new(HashMap::new()),
        };
        // 6. HEAD, packed-refs and replace refs must make sense now.
        repo.refs_store().read_head_raw(&budget)?;
        repo.refs_store().packed(&budget)?;
        repo.check_replace(&budget)?;
        Ok(repo)
    }

    pub(crate) fn refs_store(&self) -> Refs<'_> {
        Refs {
            common: &self.common,
            git_dir: &self.git_dir,
            linked: self.location.linked,
        }
    }

    pub(crate) fn budget(&self) -> Budget {
        Budget::with_account(&self.limits, Arc::clone(&self.account))
    }

    pub(crate) fn check_replace(&self, budget: &Budget) -> Result<()> {
        if let Some(d) = self.common.sub_path("refs/replace")? {
            if !d.list_here(1, "refs/replace")?.is_empty() {
                return ct(Reason::ReplaceRefs, "refs/replace/ is not empty");
            }
        }
        if self
            .refs_store()
            .packed(budget)?
            .keys()
            .any(|k| k.starts_with("refs/replace/"))
        {
            return ct(Reason::ReplaceRefs, "packed-refs holds refs/replace/");
        }
        Ok(())
    }

    /// Where the repository is.
    pub fn location(&self) -> &Location {
        &self.location
    }

    /// The local configuration (common file plus the per-worktree file).
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// `core.filemode` (default true).
    pub fn filemode(&self) -> bool {
        self.filemode
    }

    /// The limits this reader was opened with.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// `HEAD`: oid, branch, detached, unborn.
    pub fn head(&self) -> Result<crate::Retained<Head>> {
        let b = self.budget();
        self.refs_store().head(&b)
    }

    /// Every ref, loose and packed, symbolic refs resolved.
    pub fn refs(&self) -> Result<crate::Retained<crate::refs::RefList>> {
        let b = self.budget();
        self.check_replace(&b)?;
        self.refs_store().all(&b)
    }

    /// The commit a ref points at (`None` when the ref does not exist).
    /// `name` is a full ref name such as `refs/heads/main`.
    pub fn ref_oid(&self, name: &str) -> Result<Option<Oid>> {
        let b = self.budget();
        self.lookup_ref(name, &b)
    }

    /// The tip of the local branch `branch`.
    pub fn branch_tip(&self, branch: &str) -> Result<Option<Oid>> {
        let b = self.budget();
        let name = b.text(&["refs/heads/", branch])?;
        if !valid_refname(&name) {
            return ct(Reason::BadRef, format!("{name:?} is not a valid ref name"));
        }
        self.lookup_ref(&name, &b)
    }

    pub(crate) fn lookup_ref(&self, name: &str, budget: &Budget) -> Result<Option<Oid>> {
        let mut output = budget.output();
        let text = output.string(name)?;
        let mut cur = output.finish(text);
        for _ in 0..6 {
            if !(cur.starts_with("refs/") && valid_refname(&cur)) {
                return ct(Reason::BadRef, format!("{cur:?} is not a valid ref name"));
            }
            let per_worktree = self.location.linked
                && ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
                    .iter()
                    .any(|p| cur.starts_with(p));
            let dir = if per_worktree {
                &self.git_dir
            } else {
                &self.common
            };
            match dir.read(&cur, 4096, budget)? {
                Some(b) => {
                    match crate::refs::parse_ref_content(&cur, &b, Reason::BadRef, budget)? {
                        Raw::Direct(o) => return Ok(Some(o)),
                        Raw::Symbolic(t) => cur = t,
                    }
                }
                None => {
                    return Ok(self.refs_store().packed(budget)?.get(cur.as_str()).copied());
                }
            }
        }
        ct(Reason::Cycle, format!("symbolic refs from {name} loop"))
    }
}

fn check_extensions(cfg: &Config) -> Result<()> {
    for e in cfg.entries() {
        if e.section != "extensions" {
            continue;
        }
        if e.subsection.is_some() {
            return ct(Reason::UnknownExtension, e.full_key().to_string());
        }
        let v = e.value.as_deref().unwrap_or("");
        match e.key.as_str() {
            "objectformat" => {
                if v.eq_ignore_ascii_case("sha1") {
                } else if v.eq_ignore_ascii_case("sha256") {
                    return ct(Reason::Sha256, "extensions.objectFormat = sha256");
                } else {
                    return ct(
                        Reason::UnknownExtension,
                        format!("extensions.objectFormat = {v}"),
                    );
                }
            }
            "refstorage" => {
                if v.eq_ignore_ascii_case("files") {
                } else if v.eq_ignore_ascii_case("reftable") {
                    return ct(Reason::Reftable, "extensions.refStorage = reftable");
                } else {
                    return ct(
                        Reason::UnknownExtension,
                        format!("extensions.refStorage = {v}"),
                    );
                }
            }
            "partialclone" => return ct(Reason::PartialClone, "extensions.partialClone is set"),
            k if KNOWN_EXTENSIONS.contains(&k) => {}
            _ => return ct(Reason::UnknownExtension, e.full_key().to_string()),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/retained_repo.rs"]
mod retained_memory_tests;
