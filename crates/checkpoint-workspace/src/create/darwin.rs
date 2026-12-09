//! Fresh creation on macOS. The destination, registry and Git common
//! directory may each be on a separate APFS volume.

use super::*;
use crate::darwin::{apfs, check_tree};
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
        let anchor = PlatformRootedDir::open(anchor_path)?;
        let policy = apfs(&anchor, anchor_path, "the workspace destination")?;
        policy.validate_component(basename(&plan.target)?)?;
        if plan.make_parent {
            policy.validate_component(basename(parent_path)?)?;
        }
        let store = PlatformRootedDir::open(registry.store())?;
        checkpoint_store::init::require_apfs_store(&store)?;
        let common = PlatformRootedDir::open(&plan.common_dir)?;
        let admin_policy = apfs(&common, &plan.common_dir, "the Git common directory")?;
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
        check_parent(&self.anchor, &self.anchor_path)?;
        check_parent(&self.common, &plan.common_dir)?;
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
        let conflicts = |path: &Path| {
            let keys = |p: &Path| -> Option<Vec<_>> {
                p.iter()
                    .map(|part| Some(self.policy.comparison_key(part.to_str()?)))
                    .collect()
            };
            keys(path)
                .zip(keys(&plan.target))
                .is_some_and(|(left, right)| {
                    left.iter()
                        .zip(right.iter())
                        .all(|(a, b)| a.collides_with(b))
                })
        };
        for r in registry
            .list()?
            .records
            .iter()
            .filter(|r| !crate::registry::is_history(&r.state))
        {
            if conflicts(Path::new(&r.path))
                || r.restore
                    .as_ref()
                    .is_some_and(|op| op.in_progress() && conflicts(Path::new(&op.target)))
            {
                return Err(fail(
                    "ws/new-path-claimed",
                    format!("{} overlaps workspace {}", plan.target.display(), r.name),
                ));
            }
        }
        for r in crate::restore::git::registrations(&plan.common_dir) {
            if conflicts(&r.tree) {
                return Err(fail(
                    "ws/new-target-registered",
                    format!(
                        "{} overlaps Git worktree {}",
                        plan.target.display(),
                        r.tree.display()
                    ),
                ));
            }
        }
        self.check_branch(plan)
    }

    pub(super) fn check_roots(
        &self,
        registry: &Registry,
        plan: &NewPlan,
    ) -> Result<(), CheckpointError> {
        self.anchor.assert_path_binding(&self.anchor_path)?;
        self.store.assert_path_binding(registry.store())?;
        self.common.assert_path_binding(&plan.common_dir)?;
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
        let refs = std::str::from_utf8(&refs)
            .map_err(|_| fail("ws/apfs-name-conflict", "a Git branch name is not UTF-8"))?;
        for existing in refs.lines() {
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
        self.anchor.assert_path_binding(&self.anchor_path)?;
        if make_parent {
            let parent = self
                .anchor
                .create_child_root_exclusive(basename(&self.parent_path)?)?;
            self.anchor.sync_directory("")?;
            Ok(parent)
        } else {
            self.anchor.try_clone()
        }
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

    pub(super) fn make_private(&self, path: &Path) -> Result<PlatformRootedDir, CheckpointError> {
        self.common.ensure_dir_all("ckpt-staging")?;
        let staging = self.common.open_child_root_no_xdev("ckpt-staging")?;
        let name = basename(path)?;
        staging.create_private_child_root(name)
    }

    pub(super) fn exclude_marker(&self) -> Result<(), CheckpointError> {
        use std::io::Read;
        self.common.ensure_dir_all("info")?;
        let mut content = String::new();
        if let Some(file) = self.common.open_regular_file("info/exclude")? {
            file.take(1_048_577)
                .read_to_string(&mut content)
                .map_err(|err| {
                    fail(
                        "ws/new-register-failed",
                        format!("reading info/exclude: {err}"),
                    )
                })?;
            if content.len() > 1_048_576 {
                return Err(fail(
                    "ws/new-register-failed",
                    "info/exclude exceeds the read limit",
                ));
            }
        }
        if !content.lines().any(|line| line.trim() == MARKER_FILE) {
            let lead = if content.is_empty() || content.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            self.common.append_regular_file(
                "info/exclude",
                format!("{lead}{MARKER_FILE}\n").as_bytes(),
                true,
            )?;
        }
        Ok(())
    }

    pub(super) fn check_staging(
        &self,
        path: &Path,
        placed_at: Option<&Path>,
    ) -> Result<(), CheckpointError> {
        if let Some(held) = &self.parent {
            held.assert_path_binding(&self.parent_path)?;
        }
        if let Some(held) = &self.staging {
            held.assert_path_binding(path)?;
        }
        if let Some(held) = &self.tree {
            held.assert_path_binding(
                &placed_at.map_or_else(|| path.join("tree"), Path::to_path_buf),
            )?;
        }
        Ok(())
    }

    pub(super) fn unlock(&self, lock: &str) -> Result<(), CheckpointError> {
        let dir = self
            .private
            .as_ref()
            .expect("published registration was built here");
        let path = self.published.as_ref().expect("registration was published");
        dir.assert_path_binding(path)?;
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
                dir = dir.open_child_root_no_xdev(part)?;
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
    if (metadata.dev(), metadata.ino()) != (root.identity().device, root.identity().inode)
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
