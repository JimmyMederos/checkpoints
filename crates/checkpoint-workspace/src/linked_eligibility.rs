//! Opt-in native preservation consumer for one linked-worktree profile.
//!
//! This module executes and writes nothing. It does not replace ordinary
//! status/save/reclaim callers, qualify the reader's open H104/H105 contracts,
//! waive its failed performance gate, or authorize later metadata deletion.
//! `Eligible` means only that these read-only policy checks found no blocker.
//! Capture/rescue and the final concurrent-mutation/cleanup authority remain
//! separate. Queries and their recheck are not an atomic Git transaction.
//!
//! The complete original reader remains unchanged. Raw results retain their
//! managed allocation owners; the adapter's small metadata copies and bounded
//! temporary raw index (at most 16 MiB) and HEAD-log ID set (at most 65,536
//! IDs) are outside that account, not an RSS cap.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use checkpoint_fs::{ByteBudget, EntryKind, HandleIdentity, PlatformRootedDir};
use checkpoint_gitread::{
    GitRepo, Head, Index, Limits, Location, Oid, Reach, ReachOpts, Reason, RefList, RefSet,
    ReflogEntry, RepoKind, Retained, StagedChanges, StashEntry, WorktreeInfo,
};

use crate::reclaim::vcs::{self, Blocker, GitReclaim, Storage, VcsReclaim};

const ADMIN_ENTRIES: u64 = 64;
const RAW_INDEX_BYTES: u64 = 16 * 1024 * 1024;
const HEAD_LOG_IDS: usize = 65_536;

/// Frozen identities and source label supplied by the trusted enrolling
/// caller, not rediscovered as replacement authority during assessment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedEnrollment {
    pub work_tree_path: PathBuf,
    pub work_tree: HandleIdentity,
    pub git_dir: HandleIdentity,
    pub common_dir: HandleIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkedDecision {
    Eligible,
    Preserve,
}

/// Actual reader answers kept separate from the mapped legacy policy facts.
/// No raw untracked/status answer is substituted for Git ignore semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedFacts {
    pub location: Location,
    pub head: Retained<Head>,
    pub index: Retained<Index>,
    pub staged: Retained<StagedChanges>,
    pub refs: Retained<RefList>,
    pub worktrees: Retained<Vec<WorktreeInfo>>,
    pub stashes: Retained<Vec<StashEntry>>,
    pub current_head_reflog: Option<Retained<Vec<ReflogEntry>>>,
    pub all_ref_commits: Retained<Vec<Oid>>,
    pub unpushed_head: Retained<Reach>,
    pub unpushed_all: Retained<Reach>,
    pub unheld_head: Retained<Reach>,
    pub current_head_reflog_only: Retained<Reach>,
    pub orig_head_only: Option<Retained<Reach>>,
    pub admin: AdminFacts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminFacts {
    pub index_sha256: String,
    pub gitfile_sha256: String,
    pub backlink_sha256: String,
    pub commondir_sha256: String,
    pub orig_head: Option<OrigHeadFacts>,
    pub empty_refs_directory: bool,
    /// Conservative literal marker scan, not a parsed extension inventory.
    pub reuc_marker_present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrigHeadFacts {
    pub sha256: String,
    pub oid: Oid,
}

/// A named consumer verdict. Fields are read-only through accessors; this
/// observation is deliberately not a stable deletion capability.
#[derive(Debug, Clone)]
pub struct LinkedAssessment {
    decision: LinkedDecision,
    raw: Option<LinkedFacts>,
    mapped: Option<GitReclaim>,
    blockers: Vec<Blocker>,
    reader_reason: Option<Reason>,
    enrollment: LinkedEnrollment,
    limits: Limits,
    keep_branch: bool,
}

impl LinkedAssessment {
    pub fn decision(&self) -> LinkedDecision {
        self.decision
    }
    pub fn raw(&self) -> Option<&LinkedFacts> {
        self.raw.as_ref()
    }
    pub fn mapped(&self) -> Option<&GitReclaim> {
        self.mapped.as_ref()
    }
    pub fn blockers(&self) -> &[Blocker] {
        &self.blockers
    }
    pub fn reader_reason(&self) -> Option<Reason> {
        self.reader_reason
    }
}

enum Failure {
    Reader(checkpoint_gitread::CannotTell),
    Policy(Blocker),
}

impl From<checkpoint_gitread::CannotTell> for Failure {
    fn from(error: checkpoint_gitread::CannotTell) -> Self {
        Self::Reader(error)
    }
}

fn unsupported(message: &str) -> Failure {
    Failure::Policy(Blocker::verdict("ws/vcs-unsupported", message))
}

fn fs_error(_: checkpoint_format::CheckpointError) -> Failure {
    // Do not print repository config, reflog messages, or caller-controlled
    // values as diagnostics. Failure to observe is always preservation.
    Failure::Policy(Blocker::cannot_tell(
        "ws/vcs-unknown",
        "native linked-worktree filesystem evidence could not be read",
    ))
}

fn absolute_profile(path: &Path) -> bool {
    path.is_absolute()
        && path.components().all(|part| {
            matches!(
                part,
                Component::Prefix(_) | Component::RootDir | Component::Normal(_)
            )
        })
}

fn disjoint(a: &Path, b: &Path) -> bool {
    !a.starts_with(b) && !b.starts_with(a)
}

fn hash_member(root: &PlatformRootedDir, path: &str, cap: u64) -> Result<String, Failure> {
    let bytes = root
        .read_file_bounded(path, ByteBudget::custom("linked-git-metadata", cap))
        .map_err(fs_error)?
        .ok_or_else(|| unsupported("a required linked-worktree administrative file is absent"))?;
    Ok(checkpoint_format::sha256_hex(&bytes))
}

fn administrative_facts(
    tree: &PlatformRootedDir,
    git: &PlatformRootedDir,
    limits: Limits,
) -> Result<AdminFacts, Failure> {
    let held_root = git.walk_root().map_err(fs_error)?;
    let entries = git
        .walk_list(
            &held_root,
            "<linked-git-dir>",
            ByteBudget::custom("linked-git-admin-entries", ADMIN_ENTRIES),
        )
        .map_err(fs_error)?;
    let mut found = BTreeSet::new();
    for entry in entries {
        let name = entry.name.to_str().ok_or_else(|| {
            unsupported("non-UTF8 administrative names are outside the linked profile")
        })?;
        let expected = match name {
            "HEAD" | "index" | "commondir" | "gitdir" | "ORIG_HEAD" => EntryKind::File,
            "logs" | "refs" => EntryKind::Dir,
            _ => return Err(unsupported("per-worktree configuration, refs, locks, operation state or unknown administrative files must be preserved")),
        };
        if entry.kind != expected {
            return Err(unsupported(
                "a linked administrative entry has an unsupported type",
            ));
        }
        found.insert(name.to_string());
    }
    for required in ["HEAD", "index", "commondir", "gitdir"] {
        if !found.contains(required) {
            return Err(unsupported(
                "the linked administrative profile is incomplete",
            ));
        }
    }
    if found.contains("logs") {
        let entries = git
            .read_dir_bounded(
                "logs",
                ByteBudget::custom("linked-git-log-entries", ADMIN_ENTRIES),
            )
            .map_err(fs_error)?
            .ok_or_else(|| unsupported("the linked reflog directory vanished"))?;
        if entries
            .iter()
            .any(|entry| entry.name != "HEAD" || entry.kind != EntryKind::File)
        {
            return Err(unsupported(
                "unknown per-worktree reflog data must be preserved",
            ));
        }
    }
    let empty_refs_directory = found.contains("refs");
    if empty_refs_directory {
        let entries = git
            .read_dir_bounded(
                "refs",
                ByteBudget::custom("linked-git-local-ref-entries", ADMIN_ENTRIES),
            )
            .map_err(fs_error)?
            .ok_or_else(|| unsupported("the per-worktree refs directory vanished"))?;
        if !entries.is_empty() {
            return Err(unsupported("nonempty per-worktree refs must be preserved"));
        }
    }
    let orig_head = if found.contains("ORIG_HEAD") {
        let bytes = git
            .read_file_bounded("ORIG_HEAD", ByteBudget::custom("linked-orig-head", 4096))
            .map_err(fs_error)?
            .ok_or_else(|| unsupported("the observed ORIG_HEAD file vanished"))?;
        // Only trailing CR/LF bytes are trimmed; embedded lines, spaces and
        // null OIDs are unsupported, never interpreted as absent history.
        let end = bytes
            .iter()
            .rposition(|byte| !matches!(byte, b'\r' | b'\n'))
            .map_or(0, |index| index + 1);
        let oid = Oid::from_hex(&bytes[..end])
            .filter(|oid| !oid.is_null())
            .ok_or_else(|| unsupported("ORIG_HEAD must contain one non-null SHA-1 object ID"))?;
        Some(OrigHeadFacts {
            sha256: checkpoint_format::sha256_hex(&bytes),
            oid,
        })
    } else {
        None
    };
    let bytes = git
        .read_file_bounded(
            "index",
            ByteBudget::custom("linked-git-index", limits.max_index.min(RAW_INDEX_BYTES)),
        )
        .map_err(fs_error)?
        .ok_or_else(|| unsupported("the linked index vanished"))?;
    let index_sha256 = checkpoint_format::sha256_hex(&bytes);
    let reuc_marker_present = bytes.windows(4).any(|window| window == b"REUC");
    Ok(AdminFacts {
        index_sha256,
        gitfile_sha256: hash_member(tree, ".git", 4096)?,
        backlink_sha256: hash_member(git, "gitdir", 4096)?,
        commondir_sha256: hash_member(git, "commondir", 4096)?,
        orig_head,
        empty_refs_directory,
        reuc_marker_present,
    })
}

fn observe(
    tree: &PlatformRootedDir,
    enrollment: &LinkedEnrollment,
    limits: Limits,
) -> Result<(LinkedFacts, GitReclaim), Failure> {
    tree.revalidate_binding().map_err(fs_error)?;
    if !absolute_profile(&enrollment.work_tree_path) || tree.identity() != enrollment.work_tree {
        return Err(unsupported(
            "the held source differs from its enrolled linked-worktree root",
        ));
    }
    tree.assert_path_binding(&enrollment.work_tree_path)
        .map_err(fs_error)?;
    let repo = GitRepo::open(tree, limits)?;
    let location = repo.location().clone();
    if location.kind != RepoKind::Linked
        || !location.linked
        || location.shallow
        || location.work_tree != enrollment.work_tree
        || location.git_dir != enrollment.git_dir
        || location.common_dir != enrollment.common_dir
        || location.git_dir == location.common_dir
        || location.git_dir == location.work_tree
        || location.common_dir == location.work_tree
    {
        return Err(unsupported(
            "only the enrolled, non-shallow registered linked-worktree layout is admitted",
        ));
    }
    let git_path = PathBuf::from(&location.git_dir_text);
    let common_path = PathBuf::from(&location.common_dir_text);
    if !absolute_profile(&git_path)
        || !absolute_profile(&common_path)
        || !disjoint(&enrollment.work_tree_path, &git_path)
        || !disjoint(&enrollment.work_tree_path, &common_path)
    {
        return Err(unsupported(
            "linked Git/common directories must be absolute and outside the source tree",
        ));
    }
    let git = PlatformRootedDir::open(&git_path).map_err(fs_error)?;
    let common = PlatformRootedDir::open(&common_path).map_err(fs_error)?;
    if git.identity() != location.git_dir || common.identity() != location.common_dir {
        return Err(unsupported(
            "the administrative paths no longer name the enrolled directories",
        ));
    }
    let admin = administrative_facts(tree, &git, limits)?;
    let head = repo.head()?;
    if head.detached
        || head.unborn
        || head.oid.is_none()
        || head.branch.is_none()
        || !head
            .symref
            .as_ref()
            .is_some_and(|name| name.starts_with("refs/heads/"))
    {
        return Err(unsupported(
            "the first linked profile requires an attached, born HEAD",
        ));
    }
    let index = repo.index()?;
    let staged = repo.head_vs_index()?;
    let refs = repo.refs()?;
    let worktrees = repo.worktrees()?;
    let mut selected = worktrees.iter().filter(|worktree| worktree.is_current);
    let current = selected
        .next()
        .ok_or_else(|| unsupported("the current linked registry entry is absent"))?;
    if selected.next().is_some()
        || current.is_main
        || current.id != location.worktree_id
        || current.head != *head
    {
        return Err(unsupported(
            "the current linked registry entry is not unique or consistent with HEAD",
        ));
    }
    let locked = current.locked.is_some();
    let current_head_reflog = repo.worktree_head_reflog(current)?;
    let mut log_oids = BTreeSet::new();
    if let Some(log) = &current_head_reflog {
        for entry in log.iter() {
            for oid in [entry.old, entry.new] {
                if !oid.is_null() {
                    if log_oids.len() == HEAD_LOG_IDS && !log_oids.contains(&oid) {
                        return Err(unsupported(
                            "the current HEAD reflog exceeds this linked profile's ID bound",
                        ));
                    }
                    log_oids.insert(oid);
                }
            }
        }
    }
    let all_ref_commits = repo.resolve_set(&RefSet::AllRefs)?;
    let orig_head_only = if let Some(orig_head) = &admin.orig_head {
        if !repo.commit_exists(&orig_head.oid)? {
            return Err(unsupported("ORIG_HEAD does not name a verified commit"));
        }
        Some(repo.reach_oids(
            &[orig_head.oid],
            &all_ref_commits,
            ReachOpts { max_ids: 16 },
        )?)
    } else {
        None
    };
    let current_head_reflog_only = repo.reach_oids(
        &log_oids.into_iter().collect::<Vec<_>>(),
        &all_ref_commits,
        ReachOpts { max_ids: 16 },
    )?;
    let unpushed_head = repo.reach(
        &[RefSet::Head],
        &[RefSet::Remotes],
        ReachOpts { max_ids: 16 },
    )?;
    let unpushed_all = repo.reach(
        &[RefSet::Heads, RefSet::Tags, RefSet::Head],
        &[RefSet::Remotes],
        ReachOpts { max_ids: 16 },
    )?;
    let unheld_head = repo.reach(
        &[RefSet::Head],
        &[RefSet::Heads, RefSet::Tags, RefSet::Remotes],
        ReachOpts { max_ids: 16 },
    )?;
    let stashes = repo.stashes()?;
    let mapped = GitReclaim {
        storage: Storage::Outside,
        linked: true,
        git_dir: git_path,
        common_dir: common_path,
        branch: head.branch.clone(),
        detached: head.detached,
        head: head.oid.map(|oid| oid.to_hex()),
        unpushed_head: unpushed_head.count,
        unpushed_all: unpushed_all.count,
        unheld_head: unheld_head.count,
        stashes: stashes.len() as u64,
        in_progress: None,
        other_worktrees: worktrees
            .iter()
            .filter(|worktree| !worktree.is_current)
            .count() as u64,
        locked,
    };
    git.revalidate_binding().map_err(fs_error)?;
    common.revalidate_binding().map_err(fs_error)?;
    tree.revalidate_binding().map_err(fs_error)?;
    Ok((
        LinkedFacts {
            location,
            head,
            index,
            staged,
            refs,
            worktrees,
            stashes,
            current_head_reflog,
            all_ref_commits,
            unpushed_head,
            unpushed_all,
            unheld_head,
            current_head_reflog_only,
            orig_head_only,
            admin,
        },
        mapped,
    ))
}

fn linked_blockers(facts: &LinkedFacts) -> Vec<Blocker> {
    let mut blockers = Vec::new();
    for (present, code, message) in [
        (facts.index.entries.iter().any(|entry| entry.assume_unchanged || entry.skip_worktree), "ws/linked-index-hidden", "hidden index paths are unexamined and must be preserved"),
        (facts.index.entries.iter().any(|entry| entry.mode == 0o160000), "ws/linked-index-gitlink", "gitlink contents are unexamined and must be preserved"),
        (facts.index.entries.iter().any(|entry| entry.intent_to_add), "ws/linked-index-intent", "intent-to-add index state is outside the linked profile"),
        (facts.index.has_conflicts() || !facts.staged.1.is_empty(), "ws/linked-index-conflict", "conflicted index state must be preserved"),
        (!facts.staged.0.is_empty(), "ws/linked-index-staged", "all staged differences, including mode-only changes, must be preserved"),
        (facts.current_head_reflog_only.count > 0, "ws/linked-head-reflog", "this worktree HEAD reflog retains commits no shared ref reaches"),
        (facts.orig_head_only.as_ref().is_some_and(|reach| reach.count > 0), "ws/linked-orig-head", "this worktree ORIG_HEAD retains commits no shared ref reaches"),
        (facts.admin.reuc_marker_present, "ws/linked-index-reuc", "a conservative raw REUC marker match requires preserving resolve-undo index data; this may include false positives"),
        (!facts.refs.dangling_symrefs.is_empty(), "ws/linked-dangling-ref", "dangling symbolic references are outside the linked profile"),
    ] {
        if present { blockers.push(Blocker::verdict(code, message)); }
    }
    blockers
}

/// Assess the actual reader boundary. Any unsupported or incomplete answer
/// becomes a named Preserve result; no error-to-zero or Git fallback exists.
pub fn assess_linked(
    tree: &PlatformRootedDir,
    enrollment: &LinkedEnrollment,
    limits: Limits,
    keep_branch: bool,
) -> LinkedAssessment {
    let mut result = LinkedAssessment {
        decision: LinkedDecision::Preserve,
        raw: None,
        mapped: None,
        blockers: Vec::new(),
        reader_reason: None,
        enrollment: enrollment.clone(),
        limits,
        keep_branch,
    };
    match observe(tree, enrollment, limits) {
        Ok((facts, mapped)) => {
            result.blockers =
                vcs::blockers(&VcsReclaim::Git(Box::new(mapped.clone())), keep_branch);
            result.blockers.extend(linked_blockers(&facts));
            result.decision = if result.blockers.is_empty() {
                LinkedDecision::Eligible
            } else {
                LinkedDecision::Preserve
            };
            result.raw = Some(facts);
            result.mapped = Some(mapped);
        }
        Err(Failure::Reader(error)) => {
            result.reader_reason = Some(error.reason);
            result.blockers.push(Blocker::cannot_tell(
                "ws/vcs-unknown",
                format!(
                    "native linked-worktree evidence is incomplete ({}); preserve the tree",
                    error.reason.code()
                ),
            ));
        }
        Err(Failure::Policy(blocker)) => result.blockers.push(blocker),
    }
    result
}

/// Freshly reopen/query the same enrolled profile. Changes cause preservation,
/// not a replacement sample or a widened later deletion authorization.
pub fn recheck_linked(
    previous: &LinkedAssessment,
    tree: &PlatformRootedDir,
    enrollment: &LinkedEnrollment,
) -> LinkedAssessment {
    let mut current = assess_linked(tree, enrollment, previous.limits, previous.keep_branch);
    if previous.decision != LinkedDecision::Eligible
        || previous.enrollment != *enrollment
        || previous.raw != current.raw
        || previous.mapped != current.mapped
    {
        current.decision = LinkedDecision::Preserve;
        current.blockers.push(Blocker::verdict("ws/linked-evidence-changed", "linked eligibility was incomplete or its root, registration, index, refs or local facts changed; preserve the tree"));
    }
    current
}
