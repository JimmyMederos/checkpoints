//! Planning `ws new`: the source commit, the target, the checkout's
//! attributes and the manifest a checkout would write.

use super::*;

/// Plan `ws new` (reads only; writes nothing).
pub fn plan(registry: &Registry, request: NewRequest) -> Result<NewPlan, CheckpointError> {
    // One reading of each directory's configuration for the whole plan.
    let _config = crate::register::gitio::ConfigScope::enter();
    plan_inner(registry, request, true)
}

/// [`plan`] without a target: the revision, the branch, the repository, the
/// tree and how its files would come (`ws new --recycle` puts them into a
/// tree that exists). `target` is empty.
pub(crate) fn plan_source(
    registry: &Registry,
    request: NewRequest,
) -> Result<NewPlan, CheckpointError> {
    plan_inner(registry, request, false)
}

pub(super) fn plan_inner(
    registry: &Registry,
    request: NewRequest,
    with_target: bool,
) -> Result<NewPlan, CheckpointError> {
    let started = Instant::now();
    validate_name(&request.name)?;
    let listing = registry.list()?;
    let interrupted = listing
        .records
        .iter()
        .find(|r| r.name == request.name && r.state == STATE_CREATING)
        .cloned();
    if let Some(record) = listing.records.iter().find(|r| {
        r.name == request.name
            && !crate::registry::is_history(&r.state)
            && r.state != STATE_CREATING
    }) {
        return Err(refusal(
            "ws/name-taken",
            format!(
                "a workspace named `{}` is already registered ({}, {})",
                record.name, record.workspace_id, record.state
            ),
            JsonObject::from([("name", JsonValue::from(record.name.as_str()))]),
        ));
    }
    match (&interrupted, request.resume) {
        (Some(record), Resume::No) => {
            let create = record.create.as_ref();
            let message = if cfg!(windows) {
                format!(
                    "an earlier `ws new {}` (into {}) did not finish. Windows cannot resume or \
                     undo it yet (`--continue` and `--abandon` run on Linux only); use another \
                     name",
                    record.name, record.path
                )
            } else {
                format!(
                    "an earlier `ws new {}` (into {}) did not finish. Run `ckpt ws new {} \
                     --continue` to finish it, or `ckpt ws new {} --abandon` to undo it",
                    record.name, record.path, record.name, record.name
                )
            };
            return Err(refusal(
                "ws/new-interrupted",
                message,
                JsonObject::from([
                    (
                        "workspace_id",
                        JsonValue::from(record.workspace_id.as_str()),
                    ),
                    (
                        "op",
                        create.map_or(JsonValue::Null, |c| JsonValue::from(c.op.as_str())),
                    ),
                ]),
            ));
        }
        (None, Resume::Continue | Resume::Abandon) => {
            return Err(fail(
                "ws/new-nothing-to-resume",
                format!(
                    "no unfinished `ws new {}` is recorded; nothing to continue or abandon",
                    request.name
                ),
            ));
        }
        _ => {}
    }
    if let (Some(record), Some(create)) = (
        &interrupted,
        interrupted.as_ref().and_then(|r| r.create.clone()),
    ) {
        // Resuming: everything comes from the record.
        let method = if create.method == "fast" {
            Method::Fast
        } else {
            Method::Git {
                reason: "the interrupted run used git".to_string(),
            }
        };
        let mut plan = NewPlan {
            rev: create.rev.clone(),
            commit: create.commit.clone(),
            branch: create.branch.clone(),
            new_branch: create.new_branch,
            common_dir: PathBuf::from(&create.common_dir),
            target: PathBuf::from(&record.path),
            // The default workspaces directory, if the interrupted run did
            // not get as far as making it.
            make_parent: Path::new(&record.path)
                .parent()
                .is_some_and(|p| std::fs::symlink_metadata(p).is_err()),
            method,
            tree: None,
            cached: None,
            repo: None,
            resume: Some(record.clone()),
            notes: Vec::new(),
            plan_ms: 0,
            plan_steps: Vec::new(),
            request,
        };
        if plan.request.resume == Resume::Continue && plan.method == Method::Fast {
            let root = PlatformRootedDir::open(&plan.request.project_root)?;
            let repo = GitRepo::open(&root, limits()).map_err(|e| {
                fail(
                    "ws/new-resume-unreadable",
                    format!("the repository cannot be read to finish ({e})"),
                )
            })?;
            let commit = Oid::from_hex(create.commit.as_bytes()).ok_or_else(|| {
                fail(
                    "ws/new-resume-unreadable",
                    "the recorded commit is not an id",
                )
            })?;
            match import::read_tree(&repo, commit)? {
                TreeVerdict::Ok(tree) => {
                    // A tree not yet written is judged again: a conversion
                    // configured since the interrupted run would make the
                    // fast path write the wrong bytes now.
                    let placed = PlatformRootedDir::open(Path::new(&record.path))
                        .ok()
                        .and_then(|t| read_marker_at(&t).ok().flatten())
                        .is_some_and(|m| m.workspace_id == record.workspace_id);
                    if !placed {
                        if let Some(why) = checkout_transforms(
                            &plan.request.project_root,
                            &plan.common_dir,
                            &tree,
                            Some({
                                let mut check = AttrCheck::start(
                                    &plan.request.project_root,
                                    &plan.request.store,
                                    tree.tree.to_hex(),
                                );
                                check.send_paths(&tree);
                                check
                            }),
                        ) {
                            return Err(fail(
                                "ws/new-resume-changed",
                                format!(
                                    "a checkout of this commit would now be converted ({why}); \
                                     `ckpt ws new {} --abandon`, then run ws new again",
                                    record.name
                                ),
                            ));
                        }
                    }
                    plan.cached = import::lookup(&plan.request.store, &repo, &tree);
                    plan.tree = Some(tree);
                }
                TreeVerdict::Fallback(why) => {
                    return Err(fail(
                        "ws/new-resume-unreadable",
                        format!("the commit's tree cannot be read to finish ({why})"),
                    ))
                }
            }
            plan.repo = Some(repo);
        }
        plan.plan_ms = started.elapsed().as_millis() as u64;
        return Ok(plan);
    }

    let project = &request.project_root;
    let rev = request.rev.clone().unwrap_or_else(|| "HEAD".to_string());
    let mut notes = Vec::new();
    let mut fallback: Option<String> = None;
    let repo = match PlatformRootedDir::open(project)
        .map_err(|e| e.message)
        .and_then(|root| {
            GitRepo::open(&root, limits()).map_err(|e| {
                if e.reason == Reason::Sha256 {
                    "the repository uses SHA-256 object ids (extensions.objectFormat = sha256), \
                     which the in-process reader does not read"
                        .to_string()
                } else {
                    e.to_string()
                }
            })
        }) {
        Ok(repo) => Some(repo),
        Err(why) => {
            fallback = Some(format!("the repository cannot be read in-process ({why})"));
            None
        }
    };
    // 1. The commit. What the reader cannot answer (other syntax, a
    // pseudo-ref, a name it does not find) git answers.
    let no_such = || {
        refusal(
            "ws/new-no-such-rev",
            format!("{rev:?} names no commit in {}", project.display()),
            JsonObject::from([("rev", JsonValue::from(rev.as_str()))]),
        )
    };
    let commit = match repo.as_ref().map(|r| r.resolve_commit(&rev)) {
        Some(Ok(Some(oid))) => oid.to_hex(),
        Some(Err(err)) if err.reason != Reason::Unsupported => {
            // The reader refuses this repository form: git answers instead.
            fallback.get_or_insert(format!(
                "the revision cannot be read in-process ({}: {})",
                err.reason.code(),
                err.detail
            ));
            rev_parse(project, &rev)?.ok_or_else(no_such)?
        }
        _ => {
            let found = rev_parse(project, &rev)?.ok_or_else(no_such)?;
            if repo.is_some() {
                notes.push(format!("{rev:?} was resolved by `git rev-parse`"));
            }
            found
        }
    };
    // Off Linux the fast path is not built: decided now, so the attribute
    // question, the cache lookup and the checkout-transform check (four git
    // processes, each tens of milliseconds to start on Windows) are not
    // asked for an answer that cannot be used.
    if !cfg!(target_os = "linux") {
        fallback.get_or_insert_with(|| "the fast path is built for Linux only".to_string());
    }
    // The attribute question goes to git on its own thread now (it costs
    // tens of milliseconds) and is answered after the tree walk and the
    // cache lookup.
    let attr_check = match (&repo, &fallback) {
        (Some(repo), None) => Oid::from_hex(commit.as_bytes())
            .and_then(|oid| repo.commit_tree(&oid).ok())
            .map(|tree| AttrCheck::start(project, &request.store, tree.to_hex())),
        _ => None,
    };
    // 2. The branch: a name git accepts, that no ref holds, that is not
    // the prefix or the extension of a ref (`agent` against `agent/x`),
    // and that no worktree has checked out (an unborn branch): everything
    // `git worktree add -b` would refuse, refused here before anything is
    // written.
    let (branch, new_branch) = match &request.branch {
        BranchChoice::Detach => (None, false),
        BranchChoice::Default => (Some(request.name.clone()), true),
        BranchChoice::Named(b) => (Some(b.clone()), true),
    };
    // Three git calls: asked on a thread of their own, answered at the end
    // of the plan.
    let branch_check = branch.clone().map(|branch| {
        let project = project.clone();
        std::thread::spawn(move || check_new_branch(&project, &branch))
    });
    // 3. The repository's common directory.
    let common_dir = match &repo {
        Some(repo) => {
            let text = &repo.location().common_dir_text;
            let path = Path::new(text);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                project.join(path)
            };
            plain_or_refuse(path, "the repository's git directory")?
        }
        None => {
            let out = git_run(
                project,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .map_err(|e| {
                fail(
                    "ws/new-not-git",
                    format!(
                        "{} is not a git work tree git can read ({})",
                        project.display(),
                        e.reason()
                    ),
                )
            })?;
            let path = PathBuf::from(git_text(out));
            if cfg!(windows) {
                plain_or_refuse(path, "the repository's git directory")?
            } else {
                path
            }
        }
    };
    // 3b. What a hand-made registration cannot serve (R2.5): refs not in
    // the files backend, and any `gitdir:` include in effect, matched or
    // not (it can match the private admin directory and the published one
    // differently).
    refuse_unregistrable(project, &common_dir, "ws/new")?;
    // 4. The target.
    let (target, make_parent) = if with_target {
        plan_target(&request, &common_dir, &listing, &mut notes)?
    } else {
        (PathBuf::new(), false)
    };
    // 4b. Names ckpt writes at the root of a new tree, tracked by the
    // commit: refused before anything is recorded. Only for a new tree: a
    // recycle (no target here) keeps its registration and writes no
    // gitfile. A resume returns above, before this (it is Linux only, and
    // unchanged).
    if with_target {
        let fold_root = if target.as_os_str().is_empty() {
            project.to_path_buf()
        } else {
            target
                .ancestors()
                .skip(1)
                .find(|a| a.is_dir())
                .unwrap_or(project)
                .to_path_buf()
        };
        refuse_tracked_reserved(
            project,
            &commit,
            checkpoint_fs::name_semantics_at(&fold_root).case_insensitive,
        )?;
    }
    let mut steps = vec![("plan.git", started.elapsed().as_millis() as u64)];
    let step = Instant::now();
    // 5. Fast or slow.
    let mut tree = None;
    if fallback.is_none() {
        if let Some(repo) = &repo {
            let oid = Oid::from_hex(commit.as_bytes())
                .ok_or_else(|| fail("ws/new-no-such-rev", "the commit id does not parse"))?;
            match import::read_tree(repo, oid)? {
                TreeVerdict::Ok(t) => tree = Some(t),
                TreeVerdict::Fallback(why) => fallback = Some(why),
            }
        }
    }
    steps.push(("plan.tree", step.elapsed().as_millis() as u64));
    finish_plan(
        request,
        FinishInputs {
            started,
            rev,
            commit,
            branch,
            new_branch,
            common_dir,
            target,
            make_parent,
            fallback,
            tree,
            repo,
            attr_check,
            branch_check,
            notes,
            steps,
        },
    )
}

/// What [`plan_inner`] hands its last part.
pub(super) struct FinishInputs {
    started: Instant,
    rev: String,
    commit: String,
    branch: Option<String>,
    new_branch: bool,
    common_dir: PathBuf,
    target: PathBuf,
    make_parent: bool,
    fallback: Option<String>,
    tree: Option<GitTree>,
    repo: Option<GitRepo>,
    attr_check: Option<AttrCheck>,
    branch_check: Option<std::thread::JoinHandle<Result<(), CheckpointError>>>,
    notes: Vec<String>,
    steps: Vec<(&'static str, u64)>,
}

/// The target of a fresh `ws new`: `--path`, else the lowest free slot.
pub(super) fn plan_target(
    request: &NewRequest,
    common_dir: &Path,
    listing: &crate::registry::Listing,
    notes: &mut Vec<String>,
) -> Result<(PathBuf, bool), CheckpointError> {
    let project = &request.project_root;
    let raw = match &request.path {
        Some(path) => path.clone(),
        None => default_target(project, common_dir, listing).ok_or_else(|| {
            fail(
                "ws/new-target-invalid",
                "the project directory has no name to derive the workspaces directory from; \
                 give --path",
            )
        })?,
    };
    let (target, make_parent) = resolve_target(&raw)?;
    if make_parent && request.path.is_some() {
        return Err(fail(
            "ws/new-no-parent",
            format!(
                "{} does not exist; ws new creates only the workspace directory itself",
                target.parent().unwrap_or(&target).display()
            ),
        ));
    }
    if std::fs::symlink_metadata(&target).is_ok() {
        return Err(refusal(
            "ws/new-target-exists",
            format!(
                "{} already exists; ws new never writes into or replaces anything; choose \
                 another name or --path",
                target.display()
            ),
            JsonObject::from([("target", JsonValue::from(target.to_string_lossy().as_ref()))]),
        ));
    }
    // A path git still has a worktree registered at, whatever the branch
    // mode: the new registration would name the same tree as that one, its
    // branch and its index (review round 5, finding 1).
    if let Some(reg) = crate::restore::git::registered_at(common_dir, &target) {
        return Err(refusal(
            "ws/new-target-registered",
            format!(
                "{}; nothing was written. Choose another --path, or drop the registration first",
                crate::restore::git::stale_registration(common_dir, &reg)
            ),
            JsonObject::from([
                ("target", JsonValue::from(target.to_string_lossy().as_ref())),
                (
                    "registration",
                    JsonValue::from(reg.admin.to_string_lossy().as_ref()),
                ),
                ("locked", JsonValue::Bool(reg.locked)),
            ]),
        ));
    }
    let parent = target.parent().unwrap_or(&target).to_path_buf();
    if make_parent {
        refuse_unsafe_parent(parent.parent().unwrap_or(&parent))?;
    } else {
        refuse_unsafe_parent(&parent)?;
    }
    let store_real = plain_or_refuse(request.store.clone(), "the store")?;
    if target.starts_with(&store_real) {
        return Err(fail(
            "ws/new-target-in-store",
            format!(
                "{} is inside the store; a tree is never written there",
                target.display()
            ),
        ));
    }
    if target.to_str().is_none() {
        return Err(fail(
            "ws/path-not-utf8",
            "the registry stores paths as UTF-8 text",
        ));
    }
    // Staging a crashed run left beside the target is named for what it
    // holds, and its removal is advised only when no live record of this
    // project names it (review round 8).
    if let Ok(entries) = std::fs::read_dir(&parent) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(note) = staging_note(&parent, &name, listing) {
                notes.push(note);
            }
        }
    }
    Ok((target, make_parent))
}

pub(super) fn finish_plan(
    request: NewRequest,
    inputs: FinishInputs,
) -> Result<NewPlan, CheckpointError> {
    let FinishInputs {
        started,
        rev,
        commit,
        branch,
        new_branch,
        common_dir,
        target,
        make_parent,
        mut fallback,
        tree,
        repo,
        attr_check,
        branch_check,
        notes,
        mut steps,
    } = inputs;
    let project = &request.project_root;
    let step = Instant::now();
    let mut attr_check = attr_check;
    if let (None, Some(t), Some(check)) = (&fallback, &tree, attr_check.as_mut()) {
        check.send_paths(t);
    }
    // Looked up while git answers; dropped if it says to fall back.
    let mut cached = match (&fallback, &tree, &repo) {
        (None, Some(t), Some(repo)) => import::lookup(&request.store, repo, t),
        _ => None,
    };
    steps.push(("plan.cache", step.elapsed().as_millis() as u64));
    let step = Instant::now();
    if let (None, Some(t)) = (&fallback, &tree) {
        fallback = checkout_transforms(project, &common_dir, t, attr_check.take());
    }
    steps.push(("plan.attributes", step.elapsed().as_millis() as u64));
    let method = match fallback {
        None => Method::Fast,
        Some(reason) => Method::Git { reason },
    };
    if method != Method::Fast {
        cached = None;
    }
    if let Some(check) = branch_check {
        check
            .join()
            .unwrap_or_else(|_| Err(fail("ws/new-bad-branch", "the branch check panicked")))?;
    }
    let plan_ms = started.elapsed().as_millis() as u64;
    Ok(NewPlan {
        rev,
        commit,
        branch,
        new_branch,
        common_dir,
        target,
        make_parent,
        method,
        tree,
        cached,
        repo,
        resume: None,
        notes,
        plan_ms,
        plan_steps: steps,
        request,
    })
}

/// Why a `git checkout` of `tree` could write something other than the raw
/// blobs, or `None`. The configuration comes from `git config -l -z` (see
/// [`attrs::parse_git_config`]); the attributes from git itself ([`AttrCheck`]:
/// `git check-attr --cached` over every path of the tree, through a private
/// index of exactly that tree), so every source git reads (each
/// `.gitattributes` of the tree, `info/attributes`, the global and system
/// files, macros) is judged by git, on any git version (HAZARDS H145).
pub(crate) fn checkout_transforms(
    project: &Path,
    common_dir: &Path,
    tree: &GitTree,
    attrs_asked: Option<AttrCheck>,
) -> Option<String> {
    if std::env::var_os("GIT_ATTR_SOURCE").is_some() {
        return Some("GIT_ATTR_SOURCE is set".to_string());
    }
    let config = match git_run(project, &["config", "-l", "-z", "--includes"]) {
        Ok(out) => attrs::parse_git_config(&String::from_utf8_lossy(&out), common_dir),
        Err(err) => {
            return Some(format!(
                "git's configuration could not be read ({})",
                err.reason()
            ))
        }
    };
    if let Some(why) = config.autocrlf.clone().or(config.other.clone()) {
        return Some(why);
    }
    for (path, _, mode) in &tree.attributes {
        if *mode == MODE_LINK {
            return Some(format!("{path} is a symbolic link"));
        }
    }
    let Some(check) = attrs_asked else {
        return Some("git was not asked about the attributes".to_string());
    };
    match check.answer(tree) {
        Ok(answers) => answers.iter().find_map(|(path, attr, value)| {
            attrs::checked_reason(attr, value, config.eol_crlf).map(|why| format!("{path}: {why}"))
        }),
        Err(why) => Some(format!("git could not report the attributes ({why})")),
    }
}

/// The attributes that change what a checkout writes, asked of git.
pub(super) const CONVERSION_ATTRIBUTES: [&str; 6] = [
    "filter",
    "ident",
    "working-tree-encoding",
    "eol",
    "text",
    "crlf",
];

/// Every non-trivial answer (`path`, `attribute`, `value`) of `git
/// check-attr --cached` for the conversion attributes over a tree's paths.
pub(super) type AttrAnswers = Vec<(String, String, String)>;

/// `git check-attr --cached` of every path of a tree, through a private
/// index of exactly that tree (in the store's `tmp/`, removed after), on a
/// thread of its own: [`Self::start`] begins with `git read-tree`,
/// [`Self::send_paths`] hands it the paths, [`Self::answer`] waits.
pub(crate) struct AttrCheck {
    paths: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    handle: std::thread::JoinHandle<Result<(usize, AttrAnswers), String>>,
}

impl AttrCheck {
    pub(crate) fn start(project: &Path, store: &Path, tree_hex: String) -> AttrCheck {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let project = project.to_path_buf();
        let store = store.to_path_buf();
        let handle = std::thread::spawn(move || {
            let tmp = store.join("tmp");
            std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
            let index = tmp.join(format!(
                "wsnew-index-{:x}-{}.tmp",
                std::process::id(),
                new_hex(8).map_err(|e| e.message)?
            ));
            let result = (|| {
                crate::git::run_on_index(&project, &index, None, &["read-tree", &tree_hex])
                    .map_err(|e| e.reason())?;
                let input = rx.recv().map_err(|_| "no paths were given".to_string())?;
                let mut args = vec!["check-attr", "--cached", "--stdin", "-z"];
                args.extend(CONVERSION_ATTRIBUTES);
                let out = crate::git::run_on_index(&project, &index, Some(input), &args)
                    .map_err(|e| e.reason())?;
                let mut fields = out.split(|b| *b == 0);
                let mut seen = 0usize;
                let mut answers = Vec::new();
                while let Some(path) = fields.next() {
                    if path.is_empty() {
                        break;
                    }
                    let (Some(attr), Some(value)) = (fields.next(), fields.next()) else {
                        return Err("its output does not parse".to_string());
                    };
                    seen += 1;
                    if value != b"unspecified" && value != b"unset" {
                        answers.push((
                            String::from_utf8_lossy(path).into_owned(),
                            String::from_utf8_lossy(attr).into_owned(),
                            String::from_utf8_lossy(value).into_owned(),
                        ));
                    }
                }
                Ok((seen, answers))
            })();
            let _ = std::fs::remove_file(&index);
            let _ = std::fs::remove_file(index.with_extension("tmp.lock"));
            result
        });
        AttrCheck {
            paths: Some(tx),
            handle,
        }
    }

    pub(crate) fn send_paths(&mut self, tree: &GitTree) {
        let mut input = Vec::with_capacity(tree.rows.len() * 48);
        for path in tree.rows.iter().map(|r| &r.path).chain(&tree.gitlinks) {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        if let Some(tx) = self.paths.take() {
            let _ = tx.send(input);
        }
    }

    fn answer(self, tree: &GitTree) -> Result<AttrAnswers, String> {
        drop(self.paths);
        let (seen, answers) = self
            .handle
            .join()
            .map_err(|_| "the attribute check panicked".to_string())??;
        let want = (tree.rows.len() + tree.gitlinks.len()) * CONVERSION_ATTRIBUTES.len();
        if seen != want {
            return Err(format!("it answered {seen} of {want} questions"));
        }
        Ok(answers)
    }
}

/// The manifest `ws new` writes: the checkpoint's, with git's file modes
/// under the current umask (0666 / 0777 less the umask, as git creates
/// them).
pub(crate) fn manifest_for_checkout(
    manifest: &TreeManifest,
    umask: u32,
) -> Result<TreeManifest, CheckpointError> {
    let entries = manifest
        .entries()
        .iter()
        .map(|entry| match entry {
            ManifestEntry::File {
                path,
                hash,
                size,
                mode,
            } => ManifestEntry::File {
                path: path.clone(),
                hash: hash.clone(),
                size: *size,
                mode: Some(if mode.unwrap_or(0o644) & 0o111 != 0 {
                    0o777 & !umask
                } else {
                    0o666 & !umask
                }),
            },
            other => other.clone(),
        })
        .collect();
    TreeManifest::new(
        manifest.root_id().map(str::to_string),
        Vec::new(),
        None,
        entries,
    )
}

/// What to say of `<parent>/<name>` when it is a `ws new` or `ws restore`
/// staging directory: what it holds, whose it may be, and, only for a `ws
/// new` container of files no live record of this project names, how to
/// remove it. A git scratch (`-git`) holds a registration's `.git`: it is
/// described, never given a command (review round 9).
fn staging_note(parent: &Path, name: &str, listing: &crate::registry::Listing) -> Option<String> {
    let (verb, rest) = match name.strip_prefix(STAGING_PREFIX) {
        Some(rest) => ("ws new", rest),
        None => (
            "ws restore",
            name.strip_prefix(crate::restore::STAGING_PREFIX)?,
        ),
    };
    let id: String = rest.chars().take(3 + 16).collect();
    let path = parent.join(name);
    if let Some(owner) = listing
        .records
        .iter()
        .find(|r| r.workspace_id == id && !crate::registry::is_history(&r.state))
    {
        return (owner.state == STATE_CREATING || owner.state == crate::registry::STATE_RESTORING)
            .then(|| {
                if cfg!(windows) {
                    format!(
                        "{} belongs to the unfinished `{verb}` of {}, which Windows cannot \
                         finish or undo yet",
                        path.display(),
                        owner.name
                    )
                } else {
                    format!(
                        "{} belongs to the unfinished `{verb}` of {}: finish it, or `--abandon` it",
                        path.display(),
                        owner.name
                    )
                }
            });
    }
    let q = |p: &Path| crate::restore::git::q(&p.to_string_lossy());
    let whose = format!(
        "no live record of this project names it (another project's ckpt could, if one of its \
         `{verb}` runs used this directory: look before you remove it)"
    );
    let children: Vec<std::path::PathBuf> = std::fs::read_dir(&path)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    if name.ends_with("-git") {
        let registered = children
            .iter()
            .find(|c| std::fs::symlink_metadata(c.join(".git")).is_ok_and(|m| m.is_file()));
        return Some(match registered {
            Some(tree) => format!(
                "{} is a `{verb}` git scratch: {} holds the .git of a worktree registration git \
                 may still have (it may hold a branch), and nothing else; {whose}. Whether to \
                 drop that registration is yours to decide",
                path.display(),
                tree.display()
            ),
            None => format!(
                "{} is a `{verb}` git scratch holding no registration's .git; {whose}",
                path.display()
            ),
        });
    }
    if verb != "ws new" {
        return Some(format!(
            "{} is a `ws restore` staging directory; {whose}",
            path.display()
        ));
    }
    if children.is_empty() {
        return Some(format!(
            "{} is an empty `ws new` staging directory; {whose}: `rmdir -- {}`",
            path.display(),
            q(&path)
        ));
    }
    if std::fs::symlink_metadata(path.join(crate::register::evidence::SENTINEL)).is_ok() {
        return Some(format!(
            "{} was left by an interrupted `ws new` part way through placing its tree; {whose}",
            path.display()
        ));
    }
    Some(format!(
        "{} holds a tree an interrupted `ws new` wrote from the store and never placed; {whose}: \
         `rm -rf -- {}`",
        path.display(),
        q(&path)
    ))
}

/// The plan-time refusals of the atomic registration (R2.5, R3), shared
/// with `ws restore`: a ref backend other than files; any `includeIf
/// "gitdir:..."` / `"gitdir/i:..."` anywhere in the include closure,
/// whatever the conditions on the way (`register::config`); sparse
/// checkout and partial clones. An unanswered question refuses too.
pub(crate) fn refuse_unregistrable(
    project: &Path,
    common_dir: &Path,
    verb: &str,
) -> Result<(), CheckpointError> {
    use crate::register::gitio::{self, Answer};
    let restore = verb == "ws/restore";
    let unanswered = |why: String| {
        refusal(
            if restore {
                "ws/restore-git-unanswered"
            } else {
                "ws/new-git-unanswered"
            },
            format!("git did not answer ({why}); nothing was written"),
            JsonObject::new(),
        )
    };
    match gitio::files_ref_backend(common_dir) {
        Answer::Yes(_) => {}
        Answer::No => {
            return Err(refusal(
                if restore {
                    "ws/restore-ref-storage"
                } else {
                    "ws/new-ref-storage"
                },
                format!(
                    "{} keeps its refs in a backend other than files (extensions.refStorage), \
                     whose per-worktree refs a registration ckpt makes cannot hold; nothing was \
                     written",
                    common_dir.display()
                ),
                JsonObject::new(),
            ))
        }
        Answer::Unknown(why) => return Err(unanswered(why)),
    }
    match crate::register::config::unsupported_layout(project, common_dir) {
        Answer::No => {}
        Answer::Yes(what) => {
            return Err(refusal(
                if restore {
                    "ws/restore-unsupported-repository"
                } else {
                    "ws/new-unsupported-repository"
                },
                format!(
                    "{what}: a registration ckpt makes by hand would not check out or index \
                     what git does there, so ckpt does not make one. Nothing was written{}",
                    if restore {
                        "; `--files-only` restores the files without git"
                    } else {
                        ""
                    }
                ),
                JsonObject::new(),
            ))
        }
        Answer::Unknown(why) => return Err(unanswered(why)),
    }
    match crate::register::config::gitdir_include(project) {
        Answer::No => Ok(()),
        Answer::Yes(key) => Err(refusal(
            if restore {
                "ws/restore-conditional-config"
            } else {
                "ws/new-conditional-config"
            },
            format!(
                "the repository's configuration has a conditional include on the git directory \
                 ({key}); it can apply differently to the registration ckpt prepares and to the \
                 one it publishes, so ckpt does not make one here (matched now or not). Nothing \
                 was written"
            ),
            JsonObject::from([("include", JsonValue::from(key.as_str()))]),
        )),
        Answer::Unknown(why) => Err(unanswered(why)),
    }
}

/// The names ckpt writes at the root of a new tree: the marker, and the
/// gitfile's temporary (`register::admin::write_gitfile`). A commit that
/// tracks one would have that file overwritten or removed, so `ws new`
/// refuses it while planning, before anything is recorded or written.
/// Compared exactly, or under the NTFS fold where the new tree's
/// filesystem folds case (NTFS opens `.CHECKPOINT-WORKSPACE` for the
/// marker; a case-sensitive Linux tree holds both).
fn refuse_tracked_reserved(
    project: &Path,
    commit: &str,
    case_insensitive: bool,
) -> Result<(), CheckpointError> {
    let reserved = [
        crate::registry::MARKER_FILE,
        crate::register::admin::GITFILE_TEMP,
    ];
    // `--full-tree`: the commit's root, whatever directory of the
    // repository the project (and so git's working directory) is.
    let out = git_run(
        project,
        &["ls-tree", "-z", "--name-only", "--full-tree", commit],
    )
    .map_err(|e| {
        fail(
            "ws/new-not-git",
            format!(
                "listing the root of commit {commit} failed ({})",
                e.reason()
            ),
        )
    })?;
    for raw in out.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        let name = String::from_utf8_lossy(raw);
        let hit = reserved.iter().find(|r| {
            if case_insensitive {
                checkpoint_fs::ntfs::same_name_any_case(&name, r)
            } else {
                name == **r
            }
        });
        if let Some(hit) = hit {
            return Err(fail(
                "ws/new-marker-tracked",
                format!(
                    "commit {} tracks {name}, a name ckpt writes at the root of every new \
                     workspace ({hit}); registering a worktree of it would overwrite or remove \
                     a tracked file; nothing was changed",
                    short(commit)
                ),
            ));
        }
    }
    Ok(())
}

/// `path` canonical, in the plain form ([`checkpoint_fs::ntfs::canonicalize_plain`]).
/// A path with no plain Windows form is refused, so it is never compared
/// with plain ones or handed to git; any other failure keeps `path` as
/// given, as before.
fn plain_or_refuse(path: PathBuf, what: &str) -> Result<PathBuf, CheckpointError> {
    match checkpoint_fs::ntfs::canonicalize_plain(&path) {
        Ok(real) => Ok(real),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => Err(fail(
            "ws/new-path-unsupported",
            format!("ws new cannot use {what} at {}: {err}", path.display()),
        )),
        Err(_) => Ok(path),
    }
}
