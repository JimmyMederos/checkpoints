//! A read-only inventory of a linked worktree. No store or registration required.
//! Estimates and change detection only. A rescue still needs its own verification.

pub mod archive;
pub mod comparison;
pub mod discovery;
mod evidence;
mod fixture;
mod reuse;
mod storage;
pub use reuse::{quiet_since, reference_key};
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::observe::{self, is_metadata_name};
use crate::policy;
use crate::protect::Project;
use crate::registry::{worktree, MARKER_FILE};
use checkpoint_capture::ignore::{is_ignored, read_ignore_text};
use checkpoint_capture::walk::WalkBudgets;
use checkpoint_capture::{IgnoreSet, IGNORE_FILE};
use checkpoint_format::{sha256_hex, Sha256};
use checkpoint_fs::PlatformRootedDir;

#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub device: u64,
    pub inode: u64,
    /// File lengths, including all hard links.
    pub logical_bytes: u64,
    /// Blocks of regular files owned by one name only.
    pub allocated_bytes: u64,
    /// Blocks with multiple names. Excluded from all space estimates.
    pub shared_bytes: u64,
    pub rescue_files: u64,
    pub rescue_bytes: u64,
    /// Allocated bytes in detected output, excluding custom rules.
    pub output_bytes: u64,
    /// Untracked, singly linked blocks under recognizable tool layouts.
    /// Independent of whether their contents must be saved.
    pub storage: std::collections::BTreeMap<storage::Bucket, u64>,
    pub excluded: Vec<Excluded>,
    /// Populated only by the archive preview. Never authority to trim a root.
    pub binaries: Vec<archive::Binary>,
    /// A recommendation withheld an installed or ambiguous output root.
    pub archive_review_required: bool,
    pub policy_hash: Option<String>,
    pub custom: bool,
    pub newest_change: Option<SystemTime>,
    /// Relative names for a live review only. Never written to the scan cache.
    pub changes: comparison::Changes,
    pub observed_head: String,
    pub staged: bool,
    pub modified: u64,
    pub untracked: u64,
    pub ignored: u64,
    /// Git considers these untracked files work, but the rescue would skip them.
    pub untracked_excluded: u64,
    pub in_progress: Option<String>,
    pub nested: bool,
    pub nested_path: Option<String>,
    /// Store layouts fully accounted for as versioned, non-excluded data.
    pub tracked_stores: u64,
    /// An ancestor of the current HEAD of the main worktree.
    pub merged: Option<bool>,
    /// Commits absent from local remote-tracking refs. If there are no
    /// such refs, this counts the entire history reachable from HEAD.
    pub unpushed: Option<u64>,
    pub has_remote_refs: bool,
    /// The configured upstream has no matching local ref.
    pub upstream_gone: bool,
    pub fingerprint: String,
    /// Any incomplete evidence blocks a recommendation.
    pub unknown: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Excluded {
    pub path: String,
    /// A detector name or "tree"/"project" for explicit ignore files.
    pub source: String,
    pub files: u64,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
}

/// Inspect only a linked worktree belonging to this repository. The listing
/// and the tree can have diverged by the time we reach this row.
pub fn inspect(project: &Project, tree: &Path) -> Result<Facts, String> {
    inspect_mode(project, tree, false)
}

pub fn inspect_mode(project: &Project, tree: &Path, archive: bool) -> Result<Facts, String> {
    let mode = if archive { Output::Report } else { Output::Off };
    inspect_inner(project, tree, mode)
}

/// Only an explicit output review should read and hash detected output.
/// The background report keeps the original orphan-Cargo discovery path.
pub fn inspect_archives(project: &Project, tree: &Path) -> Result<Facts, String> {
    inspect_inner(project, tree, Output::Explicit)
}

/// Same verification as an explicit archive, narrowed to suggested build output.
/// Repeat this inspection, including the narrower rules, under the apply lock.
pub fn inspect_recommended(project: &Project, tree: &Path) -> Result<Facts, String> {
    inspect_inner(project, tree, Output::Recommended)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Output {
    Off,
    Report,
    Explicit,
    Recommended,
}

fn inspect_inner(project: &Project, tree: &Path, output: Output) -> Result<Facts, String> {
    let root_meta = fs::symlink_metadata(tree).map_err(|e| e.to_string())?;
    if !root_meta.is_dir() {
        return Err("the worktree is not a real directory".into());
    }
    let root = PlatformRootedDir::open(tree).map_err(|e| e.message)?;
    if root.identity().device != root_meta.dev()
        || root.identity().inode != u128::from(root_meta.ino())
    {
        return Err("worktree changed during inspection".into());
    }
    // Git and policy discovery can also walk the worktree. Stop before
    // either if even a bind mount is already visible below it.
    if checkpoint_fs::mounts::is_mount_point(tree).map_err(|e| e.0)? {
        return Err("a mounted worktree cannot move into quarantine".into());
    }
    let mounts = checkpoint_fs::mounts::nested_mounts(tree).map_err(|e| e.0)?;
    if let Some(path) = mounts.first() {
        return Err(format!("mount inside the worktree at {path:?}"));
    }
    let linked = worktree::linked(tree)
        .map_err(|e| e.message)?
        .filter(|link| checkpoint_fs::ntfs::same_path(&link.common, &project.common))
        .ok_or("Git registration is missing or belongs to another project")?;
    let mut facts = Facts {
        device: root_meta.dev(),
        inode: root_meta.ino(),
        ..Facts::default()
    };
    let mut digest = Sha256::new();
    // Explicit adoption adds a marker and changes the directory's ctime.
    // Those two changes alone must not invalidate a user's selection.
    digest.update(root_meta.dev().to_le_bytes());
    digest.update(root_meta.ino().to_le_bytes());
    // Adoption can write an id in Git's admin directory, so use stable
    // directory identities rather than the timestamps of those directories.
    for dir in [&project.dir, &project.common, &linked.git_dir] {
        let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        digest.update(meta.dev().to_le_bytes());
        digest.update(meta.ino().to_le_bytes());
    }
    let names = evidence::read(project, tree, &linked.git_dir, &mut facts, &mut digest)?;
    let rules = Rules::read(project, tree)?;
    facts.policy_hash = rules.hash.clone();
    facts.custom = rules.custom.is_some();
    digest.update(rules.custom.unwrap_or("auto"));
    digest.update(rules.hash.as_deref().unwrap_or_default());
    let mut scan = Scan {
        advice: (output == Output::Recommended).then(archive::detected::Advice::default),
        detected: matches!(output, Output::Explicit | Output::Recommended) && !facts.custom,
        archive: output != Output::Off
            && facts.custom
            && names.tracked.contains("Cargo.toml")
            && root
                .metadata("Cargo.toml")
                .map_err(|e| e.message)?
                .is_some_and(|m| m.kind == checkpoint_fs::EntryKind::File),
        facts,
        rules,
        names,
        fixtures: fixture::Fixtures::new(tree),
        digest,
        uid: checkpoint_fs::account::effective_uid().ok_or("unknown account")?,
        hard_links: HashSet::new(),
        scope: storage::Scope::default(),
        budget: WalkBudgets::default(),
    };
    if root_meta.uid() != scan.uid {
        scan.unknown("the worktree belongs to another account");
    }
    let marker = fs::symlink_metadata(tree.join(MARKER_FILE)).ok();
    if marker.is_none_or(|m| changed(&root_meta) > changed(&m) + Duration::from_secs(2)) {
        scan.facts.newest_change = Some(changed(&root_meta));
    }
    scan.walk(&root, tree, "", 0, None, None)?;
    if scan.detected {
        archive::detected::finish(tree, &root, &mut scan.facts, &mut scan.digest)?;
    } else if scan.archive {
        archive::classify(tree, &mut scan.facts)?;
    }
    for byte in scan.digest.finalize() {
        use std::fmt::Write;
        let _ = write!(scan.facts.fingerprint, "{byte:02x}");
    }
    Ok(scan.facts)
}

/// Drop only freshly recognized, Git-ignored toolchain output. The caller
/// owns release and activity checks. Never trust a supplied list of paths.
pub fn trim_output(
    project: &Project,
    tree: &Path,
    held: &PlatformRootedDir,
    expected: &str,
) -> Result<crate::reclaim::delete::Removed, checkpoint_format::CheckpointError> {
    use crate::reclaim::{delete, mounts};
    use checkpoint_format::{error::refusal, JsonObject};
    let changed = |why: String| refusal("cleanup/changed", why, JsonObject::new());
    held.assert_path_binding(tree)?;
    if let Some(blocker) = mounts::scan_tree(tree).blockers(false).first() {
        return Err(blocker.refuse("The worktree was left in place"));
    }
    let facts = inspect(project, tree).map_err(changed)?;
    if facts.fingerprint != expected
        || facts.custom
        || facts.excluded.iter().any(|e| e.source == "auto")
        || facts.output_bytes == 0
        || !facts.unknown.is_empty()
        || facts.staged
        || facts.in_progress.is_some()
        || facts.nested
        || facts.untracked_excluded != 0
        || facts.unpushed != Some(0)
    {
        return Err(changed(
            "worktree or output policy changed. Review again".into(),
        ));
    }
    let known = delete::Known::detected_only(facts.excluded.into_iter().map(|e| e.path).collect());
    held.assert_path_binding(tree)?;
    delete::remove_known(held, &known, &mut |_| {})
}

/// Before the first save there is no store to establish the project root.
/// Use the main checkout verified by Git for the prospective policy. The
/// executing reclaim must resolve the actual policy again from the store.
struct Rules {
    ignore: IgnoreSet,
    custom: Option<&'static str>,
    hash: Option<String>,
    roots: Vec<policy::detect::DetectedRoot>,
}

impl Rules {
    fn read(project: &Project, tree: &Path) -> Result<Self, String> {
        for (path, source) in [(tree, "tree"), (project.dir.as_path(), "project")] {
            let dir = PlatformRootedDir::open(path).map_err(|e| e.message)?;
            if let Some(text) = read_ignore_text(&dir)
                .map_err(|e| format!("{}: {}", path.join(IGNORE_FILE).display(), e.message))?
            {
                return Ok(Self {
                    ignore: IgnoreSet::from_text(&text),
                    custom: Some(source),
                    hash: Some(policy::file_hash(&text)),
                    roots: Vec::new(),
                });
            }
        }
        let roots = policy::detect::detect(tree);
        let patterns: Vec<_> = roots.iter().map(|root| root.pattern()).collect();
        Ok(Self {
            custom: None,
            hash: (!patterns.is_empty()).then(|| policy::auto_hash(&patterns)),
            ignore: IgnoreSet::explicit(Some(policy::AUTO_SOURCE.into()), patterns),
            roots,
        })
    }

    fn source(&self, rel: &str) -> &'static str {
        self.custom.unwrap_or_else(|| {
            self.roots
                .iter()
                // real-path: match a detector's relative rule name exactly.
                .find(|r| r.path == rel)
                .map_or("auto", |r| r.kind.name())
        })
    }
}

struct Scan<'a> {
    advice: Option<archive::detected::Advice>,
    detected: bool,
    archive: bool,
    fixtures: fixture::Fixtures<'a>,
    facts: Facts,
    rules: Rules,
    names: evidence::Names,
    digest: Sha256,
    uid: u32,
    hard_links: HashSet<u64>,
    scope: storage::Scope,
    budget: WalkBudgets,
}

fn changed(meta: &Metadata) -> SystemTime {
    UNIX_EPOCH + Duration::new(meta.ctime().max(0) as u64, meta.ctime_nsec() as u32)
}

fn stamp(digest: &mut Sha256, path: &str, meta: &Metadata) {
    digest.update(path.as_bytes());
    digest.update([0]);
    digest.update(meta.ino().to_le_bytes());
    digest.update(meta.mode().to_le_bytes());
    digest.update(meta.len().to_le_bytes());
    digest.update(meta.ctime().to_le_bytes());
    digest.update(meta.ctime_nsec().to_le_bytes());
    digest.update(meta.mtime().to_le_bytes());
    digest.update(meta.mtime_nsec().to_le_bytes());
}

impl Scan<'_> {
    fn nested(&mut self, prefix: &str) {
        self.facts.nested = true;
        self.facts.nested_path.get_or_insert_with(|| {
            if prefix.is_empty() {
                ".".into()
            } else {
                prefix.trim_end_matches('/').to_owned()
            }
        });
    }

    fn unknown(&mut self, why: &str) {
        if self.facts.unknown.len() < 5 && !self.facts.unknown.iter().any(|v| v == why) {
            self.facts.unknown.push(why.to_owned());
        }
    }

    fn walk(
        &mut self,
        dir: &PlatformRootedDir,
        path: &Path,
        prefix: &str,
        depth: usize,
        exclude: Option<usize>,
        fixture: Option<&str>,
    ) -> Result<(), String> {
        if depth > self.budget.max_depth {
            return Err("worktree depth exceeds the walk budget".into());
        }
        dir.assert_path_binding(path).map_err(|e| e.message)?;
        let before = self.budget.max_entries;
        let mut entries = dir.root_entries().map_err(|e| e.message)?;
        self.budget.max_entries = self
            .budget
            .max_entries
            .checked_sub(entries.len() as u64)
            .ok_or("worktree size exceeds the walk budget")?;
        // Some filesystems supply no entry type. Resolve the names used by
        // the two layout checks through the held directory without following.
        for entry in &mut entries {
            if entry.kind != checkpoint_fs::EntryKind::Unknown {
                continue;
            }
            if let Some(name @ ("store.json" | "heads" | "records" | "objects" | "HEAD" | "refs")) =
                entry.name.to_str()
            {
                entry.kind = dir
                    .metadata(name)
                    .map_err(|e| e.message)?
                    .ok_or("directory changed during inspection")?
                    .kind;
            }
        }
        let listing = || {
            entries
                .iter()
                .filter_map(|e| Some((e.name.to_str()?, e.kind == checkpoint_fs::EntryKind::Dir)))
        };
        if listing().any(|(name, _)| {
            (is_metadata_name(name) && !(depth == 0 && matches!(name, ".git" | MARKER_FILE)))
                || name.eq_ignore_ascii_case(".checkpoints")
        }) || observe::looks_like_bare_repo(listing())
        {
            self.nested(prefix);
            if depth > 0 {
                return Ok(());
            }
        }
        let store = observe::looks_like_store(listing());
        let tracked = self.names.tracks_store(prefix);
        let expected = if store
            && tracked
            && depth > 0
            && exclude.is_none()
            && fixture.is_none()
            && !self.facts.staged
            && self.facts.unknown.is_empty()
        {
            self.fixtures.count(&self.names.head, prefix)
        } else {
            None
        };
        if (store || tracked) && expected.is_none() {
            self.nested(prefix);
            if depth > 0 {
                return Ok(());
            }
        }
        let fixture = expected.map(|_| prefix).or(fixture);
        self.scope = self.scope.enter(
            prefix,
            entries
                .iter()
                .filter_map(|e| Some((e.name.to_str()?, e.kind))),
        );
        if let Some(advice) = &mut self.advice {
            advice.enter(
                prefix,
                listing().map(|(name, _)| name),
                exclude,
                &mut self.facts,
            );
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            let name = entry.name.to_str().ok_or("non-UTF-8 path in worktree")?;
            if is_metadata_name(name) || name.eq_ignore_ascii_case(".checkpoints") {
                continue;
            }
            let rel = format!("{prefix}{name}");
            let full = path.join(name);
            let meta = fs::symlink_metadata(&full).map_err(|e| format!("{rel:?}: {e}"))?;
            if meta.dev() != self.facts.device {
                return Err(format!("another filesystem at {rel:?}"));
            }
            stamp(&mut self.digest, &rel, &meta);
            let newest = &mut self.facts.newest_change;
            *newest = (*newest).max(Some(changed(&meta)));
            if meta.uid() != self.uid {
                self.unknown("entries belong to another account");
            } else if meta.is_file() && meta.mode() & 0o400 == 0 {
                self.unknown("the worktree contains unreadable files");
            }
            if self.names.tracked.contains(&rel) && meta.is_dir() {
                // A gitlink can name an unpopulated submodule without a .git.
                self.facts.nested = true;
                self.facts.nested_path.get_or_insert(rel);
                continue;
            }
            if observe::is_aside_name(name) {
                self.unknown("the worktree contains unfinished Checkpoints operations");
            }
            let excluded = exclude.or_else(|| {
                if rel == IGNORE_FILE || !is_ignored(&rel, &self.rules.ignore) {
                    return None;
                }
                let index = self.facts.excluded.len();
                self.facts.excluded.push(Excluded {
                    path: rel.clone(),
                    source: self.rules.source(&rel).into(),
                    ..Excluded::default()
                });
                Some(index)
            });
            if self.facts.excluded.len() > 16_384 {
                return Err("too many exclusions to report".into());
            }
            if let Some(root) = fixture {
                if excluded.is_some()
                    || (!meta.is_dir() && !self.names.tracked.contains(&rel))
                    || !self.fixtures.matches(dir, name, &rel, &meta)
                {
                    self.nested(root);
                    return Ok(());
                }
            }
            if meta.is_dir() {
                let child = dir.open_child_root_no_xdev(name).map_err(|e| e.message)?;
                let parent = self.scope;
                let ancestor = self.advice.as_ref().map(|a| a.scope);
                self.walk(
                    &child,
                    &full,
                    &format!("{rel}/"),
                    depth + 1,
                    excluded,
                    fixture,
                )?;
                self.scope = parent;
                if let (Some(advice), Some(scope)) = (&mut self.advice, ancestor) {
                    advice.scope = scope;
                    if exclude.is_none() && excluded.is_some() {
                        advice.finish_root(&mut self.facts.binaries);
                    }
                }
            } else if meta.is_file() || meta.is_symlink() {
                if excluded.is_some() {
                    let files = match &mut self.advice {
                        Some(advice) => advice.candidates(),
                        None => Some(&mut self.facts.binaries),
                    };
                    if let Some(files) = files {
                        if self.archive && files.len() < 32 {
                            if let Some(file) = archive::candidate(dir, name, &rel, &meta) {
                                files.push(file);
                            }
                        } else if self.detected
                            && !self.names.tracked.contains(&rel)
                            && !self.names.untracked.contains(&rel)
                        {
                            archive::detected::offer(files, dir, name, &rel, &meta);
                        }
                    }
                }
                self.file(&meta, &rel, excluded);
            } else {
                self.unknown("the tree contains special files that a rescue would skip");
            }
        }
        if let Some(count) = expected {
            if before - self.budget.max_entries != count {
                self.nested(prefix);
            } else if !self.facts.nested {
                self.facts.tracked_stores += 1;
            }
        }
        dir.assert_path_binding(path).map_err(|e| e.message)
    }

    fn file(&mut self, meta: &Metadata, rel: &str, excluded: Option<usize>) {
        let bytes = if meta.is_file() { meta.len() } else { 0 };
        let blocks = if meta.is_file() {
            meta.blocks() * 512
        } else {
            0
        };
        let allocated = if meta.nlink() > 1 {
            if self.hard_links.insert(meta.ino()) {
                self.facts.shared_bytes += blocks;
            }
            0
        } else {
            blocks
        };
        self.facts.logical_bytes = self.facts.logical_bytes.saturating_add(bytes);
        self.facts.allocated_bytes += allocated;
        let tracked = self.names.tracked.contains(rel);
        if !tracked && excluded.is_none() {
            let kind = if self.names.untracked.contains(rel) {
                "untracked"
            } else {
                "ignored"
            };
            self.facts.changes.add(kind, rel);
        }
        if !tracked && allocated > 0 {
            if let Some(bucket) = self.scope.bucket {
                *self.facts.storage.entry(bucket).or_default() += allocated;
            }
        }
        if let Some(index) = excluded {
            if tracked {
                self.unknown("an exclusion covers tracked files");
            }
            if self.names.untracked.contains(rel) {
                self.facts.untracked_excluded += 1;
            }
            let row = &mut self.facts.excluded[index];
            row.files += 1;
            row.logical_bytes = row.logical_bytes.saturating_add(bytes);
            row.allocated_bytes += allocated;
            if !self.facts.custom && !tracked {
                self.facts.output_bytes += allocated;
            }
        } else {
            self.facts.rescue_files += 1;
            self.facts.rescue_bytes = self.facts.rescue_bytes.saturating_add(bytes);
            if !tracked {
                if self.names.untracked.contains(rel) {
                    self.facts.untracked += 1;
                } else {
                    self.facts.ignored += 1;
                }
            }
        }
    }
}
