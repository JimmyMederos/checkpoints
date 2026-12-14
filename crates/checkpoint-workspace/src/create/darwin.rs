//! Fresh creation on macOS. The destination, registry and Git common
//! directory may each be on a separate APFS volume.

use super::*;
use crate::darwin::{check_tree, held_at, moved, open_apfs};
use crate::git;
use checkpoint_fs::{apfs::ApfsNamePolicy, EntryKind};

pub(super) struct Creation {
    anchor_path: PathBuf,
    parent_path: PathBuf,
    anchor: PlatformRootedDir,
    pub(super) common: PlatformRootedDir,
    pub(super) store: PlatformRootedDir,
    policy: ApfsNamePolicy,
    admin_policy: ApfsNamePolicy,
    pub(super) parent: Option<PlatformRootedDir>,
    pub(super) staging: Option<PlatformRootedDir>,
    pub(super) tree: Option<PlatformRootedDir>,
    pub(super) private: Option<PlatformRootedDir>,
    pub(super) published: Option<PathBuf>,
}

fn basename(path: &Path) -> Result<&str, CheckpointError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            fail(
                "ws/new-target-invalid",
                format!("invalid path {}", path.display()),
            )
        })
}

impl Creation {
    pub(super) fn preflight(registry: &Registry, plan: &NewPlan) -> Result<Self, CheckpointError> {
        if plan.resume.is_some()
            || plan.request.resume != Resume::No
            || plan.request.durability == Durability::Durable
            || plan.method == Method::Fast
        {
            return Err(fail(
                "ws/new-mode-unavailable",
                "macOS supports fresh unsynced Git checkout only",
            ));
        }
        let parent_path = plan.target.parent().expect("planned target has a parent");
        let anchor_path = if plan.make_parent {
            parent_path
                .parent()
                .expect("default workspace parent has a parent")
        } else {
            parent_path
        };
        let (anchor, policy) = open_apfs(anchor_path, "the workspace destination")?;
        policy.validate_component(basename(&plan.target)?)?;
        if plan.make_parent {
            policy.validate_component(basename(parent_path)?)?;
        }
        let store = PlatformRootedDir::open(registry.store())?;
        checkpoint_store::init::require_apfs_store(&store)?;
        let (common, admin_policy) = open_apfs(&plan.common_dir, "the Git common directory")?;
        let authority = Self {
            anchor_path: anchor_path.to_path_buf(),
            parent_path: parent_path.to_path_buf(),
            anchor,
            common,
            store,
            policy,
            admin_policy,
            parent: None,
            staging: None,
            tree: None,
            private: None,
            published: None,
        };
        authority.before_intent(registry, plan)?;
        let listing = git::run(
            &plan.request.project_root,
            &["ls-tree", "-rz", "-t", "--full-tree", &plan.commit],
        )
        .map_err(|err| fail("ws/new-git-unanswered", err.reason()))?;
        let paths = listing
            .split(|b| *b == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                // An invalid record is rejected by check_tree as an empty path.
                entry
                    .iter()
                    .position(|b| *b == b'\t')
                    .map_or(&[][..], |i| &entry[i + 1..])
            });
        check_tree(policy, paths)?;
        Ok(authority)
    }

    pub(super) fn before_intent(
        &self,
        registry: &Registry,
        plan: &NewPlan,
    ) -> Result<(), CheckpointError> {
        self.check_roots(registry, plan)?;
        let answer = git::run(
            &plan.request.project_root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map_err(|err| fail("ws/new-git-unanswered", err.reason()))?;
        let path = std::str::from_utf8(answer.strip_suffix(b"\n").unwrap_or(&answer))
            .ok()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                fail(
                    "ws/new-git-unanswered",
                    "Git did not name an absolute UTF-8 common directory",
                )
            })?;
        self.common.assert_path_binding(path)?;
        let leaf = if plan.make_parent {
            &self.parent_path
        } else {
            &plan.target
        };
        if self.anchor.metadata(basename(leaf)?)?.is_some() {
            return Err(fail(
                "ws/new-target-exists",
                format!("{} is already occupied", leaf.display()),
            ));
        }
        let ancestors = self.anchor.ancestor_identities()?.ok_or_else(|| {
            fail(
                "ws/new-target-invalid",
                "could not establish the workspace destination ancestry",
            )
        })?;
        let project = PlatformRootedDir::open(&plan.request.project_root)?;
        for root in [&self.store, &self.common, &project] {
            if root.identity() == self.anchor.identity() || ancestors.contains(&root.identity()) {
                return Err(fail("ws/new-target-nested", "the workspace destination is inside the project, store or Git common directory"));
            }
        }
        // Both sides with their links resolved (`/tmp` is `/private/tmp`),
        // compared under the destination's name rules, nesting included.
        let target = canonical(&plan.target);
        let overlap = |path: &Path, what: String| -> Result<(), CheckpointError> {
            let path = canonical(path);
            let keys = |p: &Path| -> Option<Vec<_>> {
                p.iter()
                    .map(|part| Some(self.policy.comparison_key(part.to_str()?)))
                    .collect()
            };
            let (code, how) = match (keys(&path), keys(&target)) {
                (Some(left), Some(right)) => {
                    if !left.iter().zip(&right).all(|(a, b)| a.collides_with(b)) {
                        return Ok(());
                    }
                    ("overlaps", "")
                }
                // APFS's name rules cannot compare a name that is not UTF-8.
                _ => ("cannot be compared with", " (a name is not UTF-8)"),
            };
            Err(fail(
                "ws/new-path-claimed",
                format!("{} {code} {what}{how}", plan.target.display()),
            ))
        };
        for r in registry
            .list()?
            .records
            .iter()
            .filter(|r| !crate::registry::is_history(&r.state))
        {
            overlap(Path::new(&r.path), format!("workspace {}", r.name))?;
            if let Some(op) = r.restore.as_ref().filter(|op| op.in_progress()) {
                overlap(Path::new(&op.target), format!("workspace {}", r.name))?;
            }
        }
        for r in crate::restore::git::registrations(&plan.common_dir) {
            overlap(&r.tree, format!("Git worktree {}", r.tree.display())).map_err(|mut err| {
                err.code = "ws/new-target-registered";
                err
            })?;
        }
        self.check_branch(plan)
    }

    pub(super) fn check_roots(
        &self,
        registry: &Registry,
        plan: &NewPlan,
    ) -> Result<(), CheckpointError> {
        // Each with its own name checked without following a link.
        check_parent(&self.anchor, &self.anchor_path)?;
        self.store.assert_path_binding(registry.store())?;
        check_parent(&self.common, &plan.common_dir)?;
        for dir in ["ckpt-staging", "worktrees", "info"] {
            check_dirs(&self.common, &plan.common_dir, dir)?;
        }
        self.common.check_append_target("info/exclude")
    }

    pub(super) fn check_branch(&self, plan: &NewPlan) -> Result<(), CheckpointError> {
        let Some(branch) = plan.branch.as_deref() else {
            return Ok(());
        };
        for name in branch.split('/') {
            self.admin_policy.validate_component(name)?;
        }
        let reference = format!("refs/heads/{branch}");
        let refs = git::run(
            &plan.common_dir,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        )
        .map_err(|err| fail("ws/new-git-unanswered", err.reason()))?;
        // A branch checked out but not yet made in another worktree has no
        // ref for `for-each-ref` to list: its worktree's HEAD names it.
        let worktrees = git::run(
            &plan.request.project_root,
            &["worktree", "list", "--porcelain"],
        )
        .map_err(|err| fail("ws/new-git-unanswered", err.reason()))?;
        let not_utf8 = |_| fail("ws/apfs-name-conflict", "a Git branch name is not UTF-8");
        let refs = std::str::from_utf8(&refs).map_err(not_utf8)?;
        let worktrees = std::str::from_utf8(&worktrees).map_err(not_utf8)?;
        let unborn = worktrees
            .lines()
            .filter_map(|line| line.strip_prefix("branch "));
        for existing in refs.lines().chain(unborn) {
            for (want, have) in reference.split('/').zip(existing.split('/')) {
                if want == have {
                    continue;
                }
                if self
                    .admin_policy
                    .comparison_key(want)
                    .collides_with(&self.admin_policy.comparison_key(have))
                {
                    return Err(fail(
                        "ws/apfs-name-conflict",
                        format!("Git branch {branch:?} aliases {existing:?} on the Git volume"),
                    ));
                }
                break;
            }
        }
        let parent = reference.rsplit_once('/').expect("a branch has a parent").0;
        check_dirs(&self.common, &plan.common_dir, parent)?;
        if plan.new_branch && self.common.metadata(&reference)?.is_some() {
            return Err(fail(
                "ws/new-branch-exists",
                format!("the branch name {branch:?} is occupied on the Git volume"),
            ));
        }
        check_dirs(&self.common, &plan.common_dir, &format!("logs/{parent}"))?;
        self.common
            .check_append_target(&format!("logs/{reference}"))?;
        Ok(())
    }

    pub(super) fn parent(&self, make_parent: bool) -> Result<PlatformRootedDir, CheckpointError> {
        check_parent(&self.anchor, &self.anchor_path)?;
        if !make_parent {
            return self.anchor.try_clone();
        }
        // Another `ws new` may have made it since this one's plan, and
        // stopped before its name was durable: synced here either way.
        let parent = make_dir(
            &self.anchor,
            basename(&self.parent_path)?,
            &self.parent_path,
        )?;
        self.anchor.sync_directory("")?;
        Ok(parent)
    }

    pub(super) fn create_lock(&self, id: &str) -> Result<std::fs::File, CheckpointError> {
        self.store.revalidate_binding()?;
        let rel = format!("workspaces/.new-{id}.lock");
        self.store.ensure_dir_all("workspaces")?;
        self.store.create_lock_file(&rel)?;
        let file = self
            .store
            .open_lock_file(&rel, checkpoint_fs::LockOpen::ReadWrite)?
            .ok_or_else(|| fail("ws/new-busy", "the workspace creation lock disappeared"))?;
        file.try_lock().map_err(|err| {
            fail(
                "ws/new-busy",
                format!("could not hold the workspace creation lock: {err}"),
            )
        })?;
        Ok(file)
    }

    /// P in `<common>/ckpt-staging`, and `<common>/worktrees` it will be
    /// published into, each made safe or checked as found.
    pub(super) fn make_private(
        &self,
        path: &Path,
        common_dir: &Path,
    ) -> Result<PlatformRootedDir, CheckpointError> {
        let staging = make_dir(
            &self.common,
            "ckpt-staging",
            &common_dir.join("ckpt-staging"),
        )?;
        make_dir(&self.common, "worktrees", &common_dir.join("worktrees"))?;
        staging.create_private_child_root(basename(path)?)
    }

    /// The marker line in `info/exclude`, under the file's lock, as every
    /// other ckpt writer of that file adds it. `info` is made safe first.
    pub(super) fn exclude_marker(&self, common_dir: &Path) -> Result<(), CheckpointError> {
        make_dir(&self.common, "info", &common_dir.join("info"))?;
        crate::registry::append_marker_at(&self.common, true).map_err(|why| {
            fail(
                "ws/new-register-failed",
                format!("adding {MARKER_FILE} to info/exclude failed: {why}"),
            )
        })
    }

    /// The parent, S and the tree (in S, or at the target once `placed_at`
    /// names it) are each still at their name, opened from the directory
    /// held above it without following a link or crossing a mount.
    pub(super) fn check_staging(
        &self,
        path: &Path,
        placed_at: Option<&Path>,
    ) -> Result<(), CheckpointError> {
        let Some(parent) = &self.parent else {
            return Ok(());
        };
        if self.parent_path == self.anchor_path {
            if parent.identity() != self.anchor.identity() {
                return Err(moved("the workspace parent", "it is not the destination"));
            }
        } else {
            held_at(
                &self.anchor,
                basename(&self.parent_path)?,
                parent,
                "the workspace parent",
            )?;
        }
        let Some(staging) = &self.staging else {
            return Ok(());
        };
        held_at(
            parent,
            basename(path)?,
            staging,
            "the private staging directory",
        )?;
        if let Some(tree) = &self.tree {
            match placed_at {
                None => held_at(staging, "tree", tree, "the staged tree")?,
                Some(target) => held_at(parent, basename(target)?, tree, "the placed tree")?,
            }
        }
        Ok(())
    }

    /// The private registration P is still at `path` (in `ckpt-staging`, or
    /// in `worktrees` once published), opened from the held Git directory.
    pub(super) fn check_private(
        &self,
        path: &Path,
        common_dir: &Path,
    ) -> Result<(), CheckpointError> {
        let Some(held) = &self.private else {
            return Ok(());
        };
        let what = "this run's Git registration";
        let rel = path
            .strip_prefix(common_dir)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| moved(what, "it is not named below the Git directory"))?;
        held_at(&self.common, rel, held, what)
    }

    /// The case rule git checks the tree out with: the staged tree's own
    /// volume's, read from the held tree, which the path git is given must
    /// still lead to. Without a rule nothing is checked out.
    pub(super) fn checkout_case_rule(
        &self,
        tree_path: &Path,
    ) -> Result<&'static str, CheckpointError> {
        let (Some(staging), Some(tree)) = (&self.staging, &self.tree) else {
            return Err(moved("the staged tree", "it is not held"));
        };
        held_at(staging, "tree", tree, "the staged tree")?;
        let reopened = PlatformRootedDir::open(tree_path)
            .map_err(|err| moved("the staged tree", &err.message))?;
        if reopened.identity() != tree.identity() {
            return Err(moved(
                "the staged tree",
                "its path leads to another directory",
            ));
        }
        let policy = tree.apfs_name_policy().ok_or_else(|| {
            fail(
                "ws/unsupported-filesystem",
                format!(
                    "the case rule of the APFS volume holding {} could not be read",
                    tree_path.display()
                ),
            )
        })?;
        Ok(if policy.folds_case() {
            "core.ignoreCase=true"
        } else {
            "core.ignoreCase=false"
        })
    }

    pub(super) fn unlock(&self, lock: &str, common_dir: &Path) -> Result<(), CheckpointError> {
        let dir = self
            .private
            .as_ref()
            .expect("published registration was built here");
        let path = self.published.as_ref().expect("registration was published");
        self.check_private(path, common_dir)?;
        if let Some(witness) = dir.witness_regular_file("locked")? {
            let bytes = witness.read_bounded(4096)?;
            if std::str::from_utf8(&bytes)
                .is_ok_and(|text| crate::register::admin::is_lock(text, lock))
            {
                let stage = format!(".ckpt-unlock-{}", lock.trim_start_matches("ckpt "));
                if let Some(moved) = dir.stage_witnessed_removal("locked", &stage, &witness)? {
                    dir.unlink_staged_removal(&stage, &moved)?;
                }
            }
        }
        Ok(())
    }
}

fn check_dirs(root: &PlatformRootedDir, base: &Path, path: &str) -> Result<(), CheckpointError> {
    let mut dir = root.try_clone()?;
    let mut at = base.to_path_buf();
    for part in path.split('/') {
        match dir.metadata(part)? {
            None => break,
            Some(meta) if meta.kind == EntryKind::Dir => {
                // A mount over it, or a link swapped in since, is as unsafe.
                dir = dir.open_child_root_no_xdev(part).map_err(|err| {
                    fail(
                        "ws/new-admin-unsafe",
                        format!(
                            "Git directory {path:?} cannot be entered at {part:?} ({})",
                            err.message
                        ),
                    )
                })?;
                at.push(part);
                check_parent(&dir, &at)?;
            }
            _ => {
                return Err(fail(
                    "ws/new-admin-unsafe",
                    format!("Git directory {path:?} includes an unsafe component {part:?}"),
                ))
            }
        }
    }
    Ok(())
}

fn check_parent(root: &PlatformRootedDir, path: &Path) -> Result<(), CheckpointError> {
    use std::os::unix::fs::MetadataExt;
    refuse_unsafe_parent(path)?;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|err| fail("ws/new-parent-unsafe", err.to_string()))?;
    root.assert_path_binding(path)?;
    if (metadata.dev(), u128::from(metadata.ino()))
        != (root.identity().device, root.identity().inode)
        || (metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0)
    {
        return Err(fail(
            "ws/new-parent-unsafe",
            format!(
                "{} changed or allows group or public renames",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// A directory ckpt needs below `root`: made here with mode 0755 from its
/// first instant (a stricter umask still applies; a permissive one never
/// lets the group or others write), or the one another process made
/// meanwhile, opened without following a link. Either way it must then pass
/// [`check_parent`].
fn make_dir(
    root: &PlatformRootedDir,
    name: &str,
    path: &Path,
) -> Result<PlatformRootedDir, CheckpointError> {
    let dir = match root.create_owner_writable_child_root(name) {
        Ok(dir) => {
            root.sync_directory("")?;
            dir
        }
        Err(err) if err.code == "EEXIST" => root.open_child_root_no_xdev(name).map_err(|err| {
            fail(
                "ws/new-parent-unsafe",
                format!(
                    "{} is not a plain directory ({})",
                    path.display(),
                    err.message
                ),
            )
        })?,
        Err(err) => return Err(err),
    };
    check_parent(&dir, path)?;
    Ok(dir)
}

/// `path` with the links in its existing part resolved (`/tmp` is
/// `/private/tmp`), the part that does not exist kept as written.
fn canonical(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        // real-path: macOS only.
        if let Ok(real) = std::fs::canonicalize(at) {
            return rest.iter().rev().fold(real, |whole, part| whole.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                at = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}
