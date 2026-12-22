//! Step 6: verify the tree and switch git to the new workspace.

use super::*;

impl Run<'_> {
    /// Walk the tree once more: it must hold exactly the new commit's
    /// entries (outside what `.ckptignore` names), each shown to be the
    /// commit's by its proof stamp, by the inode this run placed, or by its
    /// content. Returns the index those stats make.
    pub(super) fn verify(&mut self) -> Result<Vec<index::IndexEntry>, CheckpointError> {
        let t = Instant::now();
        let tree = self.open_tree()?;
        let policy = Policy {
            ignore: self.policy.ignore.clone(),
            boundary: Boundary::new(&self.tree_path).with_store_root(&self.store),
        };
        let walked = observe_files(&tree, &policy)?;
        if let Some(first) = walked.cannot_tell.first() {
            return Err(fail(
                "ws/cannot-tell",
                format!(
                    "{} path(s) of the tree could not be read, first {} ({}); the index is not \
                     written",
                    walked.cannot_tell.len(),
                    first.path,
                    first.code
                ),
            ));
        }
        // The carried-forward roots must be ones git ignores under the new
        // commit's rules (its .gitignore files are in place now), or `git
        // status` would show them.
        let roots: Vec<String> = walked
            .ignored_roots
            .iter()
            .map(|r| r.path.clone())
            .collect();
        if !roots.is_empty() {
            let mut args = vec![
                "ls-files",
                "--others",
                "--exclude-standard",
                "--directory",
                "--no-empty-directory",
                "--",
            ];
            args.extend(roots.iter().map(String::as_str));
            let out = git_run(&self.tree_path, &args).map_err(|e| {
                fail(
                    "ws/cannot-tell",
                    format!(
                        "git could not say whether the carried output is ignored: {}",
                        e.reason()
                    ),
                )
            })?;
            let shown = crate::create::git_text(out);
            if !shown.is_empty() {
                return Err(fail(
                    "ws/recycle-root-not-ignored",
                    format!(
                        "the new commit's .gitignore rules do not ignore the carried build output \
                         ({}), so `git status` would show it; git was not switched. Add it to \
                         {} and {}, or {}",
                        shown.lines().collect::<Vec<_>>().join(", "),
                        Path::new(&self.info().common_dir)
                            .join("info/exclude")
                            .display(),
                        self.command("--continue"),
                        self.command("--abandon")
                    ),
                ));
            }
        }
        let want: BTreeMap<&str, &ManifestEntry> = self
            .checkout
            .entries()
            .iter()
            .map(|e| (e.path(), e))
            .collect();
        let rows: HashMap<&str, (u32, Oid)> = self
            .git_tree
            .rows
            .iter()
            .map(|r| (r.path.as_str(), (r.mode, r.oid)))
            .collect();
        let present: HashSet<&str> = walked.entries.iter().map(|e| e.path.as_str()).collect();
        if let Some(extra) = walked
            .entries
            .iter()
            .find(|e| !want.contains_key(e.path.as_str()))
        {
            return Err(self.stopped(refusal(
                "ws/changed-after-verify",
                format!(
                    "{} is in the tree but neither in the rescue nor in the new commit (it was \
                     written after the tree was proven)",
                    extra.path
                ),
                JsonObject::from([("path", JsonValue::from(extra.path.as_str()))]),
            )));
        }
        if let Some(missing) = want.keys().find(|p| !present.contains(**p)) {
            return Err(self.stopped(refusal(
                "ws/changed-after-verify",
                format!("{missing} of the new commit is not in the tree (it was removed after it was placed)"),
                JsonObject::from([("path", JsonValue::from(*missing))]),
            )));
        }
        let proof_stamps = self.proof.as_ref().map(|p| &p.stamps);
        // The stat cache's racy rule: a stamp whose newest time is within the
        // margin of the proof walk's start may hide a write in the same
        // clock tick, so such a file is read again rather than trusted.
        let racy_from = self.proof.as_ref().map_or(i128::MIN, |p| {
            p.walked.started_at_ns
                - checkpoint_capture::stat_cache::DEFAULT_RACY_MARGIN.as_nanos() as i128
        });
        let mut entries = Vec::with_capacity(want.len() + self.git_tree.gitlinks.len());
        let mut kept = 0u64;
        for (path, entry) in &want {
            let (mode, oid) = rows.get(path).copied().ok_or_else(|| {
                fail(
                    "ws/recycle-index",
                    format!("{path} is not in the commit's tree"),
                )
            })?;
            let unread = |why: String| {
                fail(
                    "ws/recycle-index",
                    format!("{path} could not be read back: {why}"),
                )
            };
            let found = look(&tree, &self.tree_path, path)
                .map_err(|e| unread(e.message))?
                .ok_or_else(|| unread("it is gone".to_string()))?;
            let trusted = match entry {
                ManifestEntry::Link { target, .. } => {
                    found.kind == EntryKind::Symlink
                        && matches!(tree.symlink_target(path), Ok(Some(now)) if now == *target)
                }
                ManifestEntry::File { .. } => {
                    let by_stamp = proof_stamps
                        .and_then(|s| s.get(*path))
                        .is_some_and(|stamp| {
                            stamp.newest_ns() < racy_from && found.stamp.as_ref() == Some(stamp)
                        });
                    let by_place =
                        self.placed
                            .get(*path)
                            .is_some_and(|(ino, size, mtime, ctime)| {
                                found.id == (Some(*ino), *mtime, Some(*ctime))
                                    && found.size == *size
                            });
                    by_stamp || by_place || {
                        self.counts.rehashed += 1;
                        content_is(&tree, path, entry, &found)
                    }
                }
            };
            if !trusted {
                // Wrong bytes are kept where they are and named, in every
                // mode: nothing can tell an edit from a torn copy (review
                // round 4, finding 1).
                let hint = if self.info().no_sync {
                    "; this recycle ran with --no-sync, so it may be a file a power loss tore, \
                     or an edit: nothing tells them apart, and it is in no rescue. Copy it out \
                     first; then delete it and `--continue` writes the commit's file again"
                } else {
                    ""
                };
                return Err(self.stopped(refusal(
                    "ws/changed-after-verify",
                    format!(
                        "{path} is not the new commit's file (it changed after it was proven or \
                         placed){hint}"
                    ),
                    JsonObject::from([("path", JsonValue::from(*path))]),
                )));
            }
            if !self.placed.contains_key(*path) {
                kept += 1;
            }
            entries.push(index::IndexEntry {
                path: path.as_bytes().to_vec(),
                mode,
                oid: oid.0,
                stat: found.stat,
            });
        }
        for (gitlink, oid) in &self.git_tree.gitlink_oids {
            let meta = tree.metadata(gitlink);
            if !matches!(meta, Ok(Some(meta)) if meta.kind == EntryKind::Dir) {
                return Err(fail(
                    "ws/recycle-index",
                    format!("the submodule directory {gitlink} is missing"),
                ));
            }
            entries.push(index::IndexEntry {
                path: gitlink.as_bytes().to_vec(),
                mode: MODE_GITLINK,
                oid: oid.0,
                stat: index::EntryStat::default(),
            });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        if self.counts.kept == 0 {
            self.counts.kept = kept;
        }
        self.timings.push(("verify", ms(t)));
        Ok(entries)
    }

    /// The new branch (made at the commit, never moving a ref that exists),
    /// the index, and HEAD.
    pub(super) fn switch_git(
        &mut self,
        entries: &[index::IndexEntry],
    ) -> Result<GitOutcome, CheckpointError> {
        let t = Instant::now();
        let info = self.info().clone();
        let common = PathBuf::from(&info.common_dir);
        let tree = self.tree_path.clone();
        let admin = registration_of(&tree.join(".git"), &common).ok_or_else(|| {
            fail(
                "ws/recycle-git-lost",
                format!(
                    "{} is no longer a registered worktree of {}; its files are the new \
                     commit's, but git cannot be switched. {} lets go of it",
                    tree.display(),
                    common.display(),
                    self.command("--abandon")
                ),
            )
        })?;
        let message = format!("ckpt ws new --recycle: {}", self.new.name);
        // Has this operation already moved HEAD? Judged from git itself: HEAD
        // is the symbolic ref of the new branch, or (detached) the record says
        // the move was begun and HEAD is the commit.
        let symbolic = git_run(&tree, &["symbolic-ref", "-q", "HEAD"])
            .map(crate::create::git_text)
            .ok();
        let head_now = git_run(&tree, &["rev-parse", "--verify", "--quiet", "HEAD"])
            .map(crate::create::git_text)
            .ok();
        let moved = match &info.branch {
            Some(branch) => symbolic.as_deref() == Some(format!("refs/heads/{branch}").as_str()),
            None => {
                info.git_step.as_deref() == Some(GIT_HEAD_MOVED)
                    && symbolic.is_none()
                    && head_now.as_deref() == Some(info.commit.as_str())
            }
        };
        if !moved {
            self.last_git_look(&tree, symbolic.as_deref(), head_now.as_deref())?;
        }
        if let (Some(branch), true) = (&info.branch, info.new_branch) {
            let full = format!("refs/heads/{branch}");
            let ours = info.git_step.is_some();
            // A branch checked out in another worktree is never taken.
            if let Some(other) = checked_out_elsewhere(&common, &full, &tree) {
                return Err(fail(
                    "ws/recycle-branch-taken",
                    format!(
                        "branch {branch} is checked out in another worktree ({other}); git was \
                         not switched. {} lets go of the tree",
                        self.command("--abandon")
                    ),
                ));
            }
            match git_run(&common, &["rev-parse", "--verify", "--quiet", &full]) {
                Ok(out) if ours && crate::create::git_text(out.clone()) == info.commit => {}
                Ok(out) if ours => {
                    // This recycle's branch, moved on since it stopped:
                    // commits were made on it. They are kept; nothing is
                    // switched over them.
                    return Err(fail(
                        "ws/recycle-branch-moved",
                        format!(
                            "branch {branch}, which this recycle made at {}, is now at {}: \
                             commits were made on it since the recycle stopped. They are kept \
                             and git was not switched further. Keep working there (the tree is \
                             not a registered workspace until this finishes), or {} to let go of \
                             it with the branch and the commits as they are",
                            short(&info.commit),
                            short(&crate::create::git_text(out)),
                            self.command("--abandon")
                        ),
                    ));
                }
                Ok(_) => {
                    return Err(fail(
                        "ws/recycle-branch-taken",
                        format!(
                            "a branch {branch} exists that this recycle did not make (it was \
                             made after the recycle looked); it was left alone and git was not \
                             switched. Pick another name for one of them: {} lets go of this \
                             recycle (the tree keeps the files of {})",
                            self.command("--abandon"),
                            short(&info.commit)
                        ),
                    ))
                }
                Err(_) => {
                    // Recorded first: a resume then knows a branch at the
                    // commit is this operation's own.
                    self.set_git_step(GIT_BRANCH_MADE)?;
                    let created = format!("branch: Created from {}", info.commit);
                    ref_writing(
                        &common,
                        &["update-ref", "-m", &created, &full, &info.commit, ""],
                    )
                    .map_err(|e| {
                        fail(
                            "ws/recycle-git-failed",
                            format!("git could not make branch {branch}: {}", e.reason()),
                        )
                    })?;
                }
            }
        }
        if moved {
            // HEAD was moved by an earlier run of this operation, and the
            // index may still be the old one. Whatever it is, it must hold
            // nothing staged: it must be exactly the new commit's tree (this
            // run's index, written already) or exactly the old commit's (not
            // written yet); anything else was staged since and would be lost
            // when the index is replaced (review round 2, finding 2). HEAD is
            // left first and the index second, so a crash between them is
            // this case.
            let same_as = |rev: &str| {
                git_run(&tree, &["diff-index", "--cached", "--quiet", rev, "--"]).is_ok()
            };
            let old_head = info.git.as_ref().and_then(|g| g.head.clone());
            let clean = same_as(&info.commit) || old_head.as_deref().is_some_and(same_as);
            if !clean {
                return Err(fail(
                    "ws/recycle-staged",
                    format!(
                        "the index of {} holds changes staged after the recycle stopped (it is \
                         neither the old commit's nor the new one's); it would be replaced, so \
                         nothing was changed. Commit them (or stash them: {}), then {}",
                        tree.display(),
                        advice::code(&format!(
                            "git -C {} stash",
                            advice::quoted(&tree.to_string_lossy())
                        )),
                        self.command("--continue")
                    ),
                ));
            }
            if let crate::reclaim::VcsReclaim::Git(facts) =
                crate::reclaim::vcs::probe_last_look(&tree)
            {
                if let Some(kind) = facts.in_progress {
                    return Err(fail(
                        "ws/vcs-in-progress",
                        format!(
                            "a {kind} was started in {} after the recycle stopped; finish or \
                             abort it, then {}",
                            tree.display(),
                            self.then_again()
                        ),
                    ));
                }
            }
        }
        if !moved {
            self.drop_worktree_state(&admin)?;
            crash_point("ws-recycle:worktree-refs-dropped");
            self.set_git_step(GIT_HEAD_MOVED)?;
        }
        let head = match &info.branch {
            Some(branch) => ref_writing(
                &tree,
                &[
                    "symbolic-ref",
                    "-m",
                    &message,
                    "HEAD",
                    &format!("refs/heads/{branch}"),
                ],
            ),
            None => ref_writing(
                &tree,
                &[
                    "update-ref",
                    "--no-deref",
                    "-m",
                    &message,
                    "HEAD",
                    &info.commit,
                ],
            ),
        };
        head.map_err(|e| {
            fail(
                "ws/recycle-git-failed",
                format!("git could not point HEAD at the new commit: {}", e.reason()),
            )
        })?;
        crash_point("ws-recycle:head-moved-index-unwritten");
        let bytes = index::encode(entries)?;
        replace_index(&admin, &bytes).map_err(|e| {
            fail(
                "ws/recycle-git-failed",
                format!(
                    "the index of {} could not be written ({e}); another git may be running \
                     there (or one that stopped left {}): `--continue` when it is done",
                    tree.display(),
                    admin.join("index.lock").display()
                ),
            )
        })?;
        crate::registry::exclude_marker_from_git(&tree);
        self.timings.push(("git", ms(t)));
        Ok(GitOutcome {
            kind: "attached",
            detail: format!(
                "{} {} at {}; the previous branch {} is untouched",
                tree.display(),
                match &info.branch {
                    Some(b) => format!("is on new branch {b}"),
                    None => "is detached".to_string(),
                },
                short(&info.commit),
                info.git
                    .as_ref()
                    .and_then(|g| g.branch.clone())
                    .unwrap_or_else(|| "(none: it was detached)".to_string())
            ),
            commands: Vec::new(),
        })
    }

    /// The checks that also run when git is switched, made right before the
    /// first removal: the tree is still a registered worktree of the
    /// repository, git is where the recycle saw it (HEAD, nothing staged, no
    /// detached commit, no operation in progress), and the carried roots
    /// are real directories the new commit's rules ignore.
    pub(super) fn before_clearing(&self) -> Result<(), CheckpointError> {
        let info = self.info();
        let common = PathBuf::from(&info.common_dir);
        if registration_of(&self.tree_path.join(".git"), &common).is_none() {
            return Err(fail(
                "ws/recycle-not-linked",
                format!(
                    "{} is no longer a registered worktree of {}; nothing was removed",
                    self.tree_path.display(),
                    common.display()
                ),
            ));
        }
        let symbolic = git_run(&self.tree_path, &["symbolic-ref", "-q", "HEAD"])
            .map(crate::create::git_text)
            .ok();
        let head_now = git_run(
            &self.tree_path,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
        )
        .map(crate::create::git_text)
        .ok();
        self.last_git_look(&self.tree_path, symbolic.as_deref(), head_now.as_deref())?;
        // The new branch, as `ws new` judged it at plan time, asked again
        // (review round 3, finding 6): not made meanwhile, nothing above or
        // below it, checked out nowhere.
        // Before the clearing record a refusal undoes the records, so the
        // recycle is simply run again; in a resumed clearing the run is part
        // way and its flags are fixed (review round 4, finding 4).
        let part_way = info.phase == RECYCLE_CLEARING;
        let again = self.then_again();
        if let (Some(branch), true, None) = (&info.branch, info.new_branch, &info.git_step) {
            crate::create::check_new_branch(&common, branch).map_err(|err| {
                if !part_way {
                    return err;
                }
                refusal(
                    err.code,
                    format!(
                        "{} (this resumed recycle keeps the branch it was started with: \
                         --continue takes no --branch or --detach). Nothing more was changed. \
                         Resolve that branch and {}, or {} and recycle again with another \
                         --branch",
                        err.message,
                        self.command("--continue"),
                        self.command("--abandon")
                    ),
                    err.detail.clone(),
                )
            })?;
        }
        // A lock git left (or a git running there now) would stop the
        // switch after the tree is converted: met here instead (finding 7).
        if let Some(admin) = registration_of(&self.tree_path.join(".git"), &common) {
            let mut locks = vec![admin.join("index.lock"), admin.join("HEAD.lock")];
            if let Some(branch) = &info.branch {
                locks.push(common.join(format!("refs/heads/{branch}.lock")));
            }
            if let Some(lock) = locks.iter().find(|l| !staging::gone(l)) {
                return Err(fail(
                    "ws/recycle-git-locked",
                    format!(
                        "{} exists: a git is working in {} now, or one that stopped left it. \
                         Nothing {}was changed. If no git process is running there{}, it is \
                         stale: remove it and {again}",
                        lock.display(),
                        self.tree_path.display(),
                        if part_way { "more " } else { "" },
                        if cfg!(windows) {
                            String::new()
                        } else {
                            format!(" (`ps`, `lsof {}`)", q(&lock.to_string_lossy()))
                        }
                    ),
                ));
            }
        }
        let roots: Vec<String> = self
            .proof
            .as_ref()
            .map(|p| {
                p.walked
                    .ignored_roots
                    .iter()
                    .map(|r| r.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        carried_roots_check(
            (&self.tree_path, &self.project),
            &common,
            &info.commit,
            &roots,
            &self.store,
            None,
        )
    }

    /// The last look at what lives only in the worktree's git state, right
    /// before HEAD moves and the index is replaced: HEAD must be where the
    /// recycle saw it (a commit, a checkout or a reset since refuses, with
    /// everything kept), with nothing staged, no commit only a detached HEAD
    /// or a ref of this worktree holds, and no operation in progress.
    pub(super) fn last_git_look(
        &self,
        tree: &Path,
        symbolic: Option<&str>,
        head_now: Option<&str>,
    ) -> Result<(), CheckpointError> {
        let info = self.info();
        let old = info.git.as_ref();
        let old_head = old.and_then(|g| g.head.as_deref());
        let old_ref = old
            .and_then(|g| g.branch.as_deref())
            .map(|b| format!("refs/heads/{b}"));
        if head_now != old_head || symbolic.map(str::to_string) != old_ref {
            return Err(fail(
                "ws/recycle-head-moved",
                format!(
                    "HEAD of {} moved after the recycle looked (it was {} {}, it is {} {}): a \
                     commit, checkout or reset was made there. Git was not switched and nothing \
                     of it was changed{}",
                    tree.display(),
                    old_ref.as_deref().unwrap_or("detached at"),
                    old_head.map_or("?", short),
                    symbolic.unwrap_or("detached at"),
                    head_now.map_or("?", short),
                    if info.phase == RECYCLE_INTENT {
                        String::new()
                    } else {
                        format!(
                            "; {} lets go of the tree with everything in it",
                            self.command("--abandon")
                        )
                    }
                ),
            ));
        }
        staged_check(tree)?;
        match crate::reclaim::vcs::probe_last_look(tree) {
            crate::reclaim::VcsReclaim::Git(facts) => {
                if facts.detached && facts.unheld_head > 0 {
                    return Err(fail(
                        "ws/detached-commits",
                        format!(
                            "HEAD of {} is detached with {} commit(s) that no branch, tag or \
                             remote holds; moving HEAD would strand them. Make a branch for them \
                             ({}), then {}",
                            tree.display(),
                            facts.unheld_head,
                            branch_command(tree, ""),
                            self.then_again()
                        ),
                    ));
                }
                if let Some(kind) = facts.in_progress {
                    return Err(fail(
                        "ws/vcs-in-progress",
                        format!(
                            "a {kind} was started in {} after the recycle looked; finish or \
                             abort it, then {}",
                            tree.display(),
                            self.then_again()
                        ),
                    ));
                }
                worktree_state_check(tree, &facts.git_dir, &self.then_again())
            }
            _ => Err(fail(
                "ws/cannot-tell",
                format!(
                    "the git state of {} could not be read for the last look before it is \
                     switched",
                    tree.display()
                ),
            )),
        }
    }
}
