//! The bounded recursive walk through the
//! [`checkpoint_fs::RootedDir`] rooted authority, with these rules:
//!
//! - **boundary BEFORE ignore**: a candidate
//!   inside the declared store root ("checkpoint-store"), inside a declared
//!   floor path ("state-lane-floor"), or under any `.git` segment is
//!   excluded from the walk before `.ckptignore` is consulted — a user
//!   negation cannot pull a protected path back in. The other version
//!   control tools' metadata directories (`.jj`, `.sl`) are protected exactly
//!   like `.git`: they are not project data and are never captured.
//! - **ignore BEFORE name checks** (capture walks): a path `.ckptignore`
//!   excludes is skipped before its name is checked for portability, so a
//!   log named with an ISO timestamp (a colon) can be ignored instead of
//!   refusing the save. A name that is not ignored and cannot be recorded
//!   (colon, trailing dot or space, reserved device name, not UTF-8)
//!   refuses `files/unreadable-directory` with code `invalid-name`, naming
//!   the path and the exact `.ckptignore` line (`detail.pattern`) that
//!   leaves it out. A non-UTF-8 name is named, and matched against the
//!   ignore rules, with each invalid byte escaped as `\xNN`. An observing
//!   walk ([`observe_tree`]) still checks names first; see `walk_dir`.
//! - links are recorded AS LINKS (`{path, kind:"link", target}`) and never
//!   followed; directories recurse WITHOUT emitting dir rows;
//!   files carry `{path, kind:"file", size, mode}` where mode is `Some`
//!   only where the platform observes POSIX modes (win32: `None`, the
//!   field omitted); special types are named into `skipped`.
//! - an unreadable directory refuses the WHOLE capture
//!   (`files/unreadable-directory`, detail `{path, code, remedy}` naming
//!   `.ckptignore`, `:184-209`) — nothing is swallowed, no partial
//!   manifest is invented.
//! - a MOUNT POINT is never descended into: a bind mount, another
//!   filesystem or a container volume mounted inside the tree is somebody
//!   else's data that merely appears there, and saving it as project data
//!   would copy a foreign filesystem into the store. The mount points come
//!   from the kernel's mount table (a same-filesystem bind mount has the
//!   parent's `st_dev`, so no device comparison finds it), and every
//!   directory is also opened with the kernel's own refusal to cross a mount
//!   as a backstop for one that appears mid-walk. Each is reported in
//!   [`WalkOutput::mounts`], never silently dropped. A mount table that
//!   cannot be read refuses a capture (`files/mount-table-unreadable`) and is
//!   an unreadable path to an observation.
//! - budgets: explicit depth + total-entry ceilings;
//!   breach refuses `files/walk-budget-exceeded`. Valid small trees are
//!   unaffected.
//!
//! # Cost per file
//!
//! The walk holds the handle of the directory it is standing in and asks the
//! kernel about each entry RELATIVE TO THAT HANDLE (`statx(dirfd, name,
//! AT_SYMLINK_NOFOLLOW)` on Linux): one syscall per file, no per-file path
//! resolution, no file opened. The stat it makes is kept
//! ([`WalkedEntry::stamp`]) for metadata observations and historical cache
//! recording. Capture and content comparison still read every selected file.
//! Statting on a thread pool was measured and does not pay on a warm tree
//! (same CPU, same wall), so files are statted inline, in discovery order.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, RootedDir};

use crate::ignore::{is_ignored, IgnoreSet, IGNORE_FILE};
use crate::stat_cache::StatStamp;
use crate::utf16_code_unit_cmp;

/// The remedy every walk refusal names: the user's own ignore file.
pub const REMEDY: &str = IGNORE_FILE;

/// Explicit walk ceilings. Defaults: 512 depth = [`checkpoint_fs::MAX_PATH_COMPONENTS`];
/// 4 Mi entries, enough for a million-file monorepo several times over and
/// still a bound against a runaway walk. An entry costs roughly 200 bytes
/// plus its path while the walk holds it, so the ceiling is a few hundred
/// MiB to about a GiB of memory, and the walk additionally refuses past
/// 1 GiB of path text whatever the entry count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkBudgets {
    pub max_depth: usize,
    pub max_entries: u64,
}

impl Default for WalkBudgets {
    fn default() -> Self {
        WalkBudgets {
            max_depth: 512,
            max_entries: 4 * 1024 * 1024,
        }
    }
}

/// One walked non-file-special row: either a link (never followed) or a file
/// with its walk-time facts. No directory rows exist anywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalkEntryKind {
    Link {
        /// Verbatim readlink data; may point anywhere, including outside
        /// the root — it is data, never a path this authority resolves.
        target: String,
    },
    File {
        size: u64,
        /// Permission bits masked `0o7777`, `None` where unobservable
        /// (win32).
        mode: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkedEntry {
    pub path: String,
    pub kind: WalkEntryKind,
    /// The stat tuple of the walk's own lstat of this file, when the
    /// platform's rooted backend reports one in that same call (Linux). It
    /// can be used as the pre-read metadata observation when recording a
    /// historical cache row. It never proves unchanged content. Always
    /// `None` for links.
    pub stamp: Option<StatStamp>,
}

/// WHAT was skipped, not merely that something was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRow {
    pub path: String,
    pub kind: String,
}

#[derive(Debug, Clone, Default)]
pub struct WalkOutput {
    pub entries: Vec<WalkedEntry>,
    pub skipped: Vec<SkippedRow>,
    /// Mount points the walk did not enter (relative paths, sorted): data
    /// that lives on another filesystem and is not part of this tree.
    pub mounts: Vec<String>,
    /// Why the mount table could not be read, when a walk that only reads went
    /// on without it. Bind mounts of the same filesystem may then go
    /// undetected on a kernel without `openat2`.
    pub mount_table_unreadable: Option<String>,
}

/// An outermost path the ignore set matched. The walk does not descend into
/// it, so `kind` tells an observer whether there is anything beneath to
/// account for (`Dir`) or the row is the whole story.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunedRow {
    pub path: String,
    pub kind: EntryKind,
}

/// A path an observing walk could not read, with the code that says why
/// (an errno spelling such as `EACCES`, or `invalid-name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableRow {
    pub path: String,
    pub code: String,
}

/// What an observing walk may be told beyond the capture boundary.
#[derive(Debug, Clone, Copy, Default)]
pub struct ObserveOptions<'a> {
    /// Directory or file names (any depth) that other tools own, such as
    /// `.jj` and `.sl`, treated like `.git`: never walked, reported apart.
    pub extra_protected_names: &'a [&'a str],
}

/// The result of [`observe_tree`]: the same entries a capture would take,
/// plus everything a capture leaves out or refuses on, named rather than
/// dropped.
#[derive(Debug, Clone, Default)]
pub struct ObservedWalk {
    pub walk: WalkOutput,
    /// Outermost paths matched by the ignore set, in discovery order.
    pub ignored: Vec<PrunedRow>,
    /// Outermost protected paths (`.git`, the store, floors, extra names).
    pub protected: Vec<String>,
    /// Paths that could not be listed, inspected or named portably. A
    /// capture refuses the whole tree on the first of these; an observation
    /// keeps going so every one is reported.
    pub unreadable: Vec<UnreadableRow>,
}

/// The capture boundary: containment-computed, never string-prefixed, and
/// checked BEFORE the user's ignore set. All paths are normalized lexically at
/// construction — NOT symlink resolution (symlinks are never resolved here).
#[derive(Debug, Clone)]
pub struct Boundary {
    /// The capture root, lexically resolved.
    pub root: PathBuf,
    /// Another tool's store location, when one is declared. A capture that
    /// can swallow its own store contents is the sealing-key defect wearing
    /// different clothes; boundary name `"checkpoint-store"`.
    pub store_root: Option<PathBuf>,
    /// Declared state-lane floors living inside the root. DECLARED, never
    /// discovered; boundary name `"state-lane-floor"`.
    pub floor_paths: Vec<PathBuf>,
}

impl Boundary {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Boundary {
            root: lexical_resolve(&root.into()),
            store_root: None,
            floor_paths: Vec::new(),
        }
    }

    pub fn with_store_root(mut self, store_root: impl Into<PathBuf>) -> Self {
        self.store_root = Some(lexical_resolve(&store_root.into()));
        self
    }

    pub fn with_floor_paths(mut self, floor_paths: Vec<PathBuf>) -> Self {
        self.floor_paths = floor_paths.iter().map(|p| lexical_resolve(p)).collect();
        self
    }
}

/// Lexically resolve a path: absolutize against cwd, collapse
/// `.`/`..`/duplicate separators. NEVER touches the filesystem (no symlink
/// resolution).
pub use checkpoint_fs::lexical_resolve;

/// Lexical containment: answers true for the path ITSELF,
/// which is the ordinary case — a floor is usually a file.
pub fn is_inside_dir(dir: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(dir).is_ok()
}

/// Which boundary protects this relative path, if any? Order:
/// store root first, then floors, then the VCS-metadata name scan
/// ([`VCS_METADATA_NAMES`]) over the RELATIVE components (so a directory
/// literally named `.git`, `.jj` or `.sl` anywhere in the tree is
/// protected, whatever its ancestors look like).
pub fn protected_boundary(boundary: &Boundary, rel: &str) -> Option<&'static str> {
    let candidate = join_rel(&boundary.root, rel);
    if let Some(store) = &boundary.store_root {
        if is_inside_dir(store, &candidate) {
            return Some("checkpoint-store");
        }
    }
    for floor in &boundary.floor_paths {
        if is_inside_dir(floor, &candidate) {
            return Some("state-lane-floor");
        }
    }
    checkpoint_format::layout::protected_metadata_name(rel)
}

pub use checkpoint_format::layout::{VCS_METADATA_NAMES, WORKSPACE_MARKER};

fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for segment in rel.split('/') {
        p.push(segment);
    }
    p
}

/// Walk the whole tree rooted at the authority, honoring the ignore set and
/// the boundary, under explicit budgets. Returns entries + skipped, both
/// sorted by UTF-16 code-unit order of their paths.
pub fn walk_tree<D: DirHandle + Sync>(
    root: &RootedDir<D>,
    boundary: &Boundary,
    ignore: &IgnoreSet,
    budgets: WalkBudgets,
) -> Result<WalkOutput, CheckpointError> {
    walk_with(root, boundary, ignore, budgets, None, false).map(|observed| observed.walk)
}

/// [`walk_tree`] for a reader that ACTS on what it sees (a restore deletes
/// what the checkpoint does not hold): where the mount table cannot be read
/// the walk refuses (`files/mount-table-unreadable`) instead of carrying on
/// with weaker signals. Saving is not destructive and uses [`walk_tree`],
/// which falls back and says so in [`WalkOutput::mount_table_unreadable`].
pub fn walk_tree_strict<D: DirHandle + Sync>(
    root: &RootedDir<D>,
    boundary: &Boundary,
    ignore: &IgnoreSet,
    budgets: WalkBudgets,
) -> Result<WalkOutput, CheckpointError> {
    walk_with(root, boundary, ignore, budgets, None, true).map(|observed| observed.walk)
}

/// The same walk, for a reader that only LOOKS (`ws status`, never a
/// capture): every rule of [`walk_tree`] holds (boundary before ignore,
/// links never followed, the same budgets), but a path that cannot be
/// listed, inspected or named portably is recorded in
/// [`ObservedWalk::unreadable`] instead of refusing the whole walk, and the
/// outermost ignored and protected paths are returned so they can be
/// accounted for. Budget breaches still refuse: a walk that stopped early
/// has no honest totals.
pub fn observe_tree<D: DirHandle + Sync>(
    root: &RootedDir<D>,
    boundary: &Boundary,
    ignore: &IgnoreSet,
    budgets: WalkBudgets,
    options: ObserveOptions<'_>,
) -> Result<ObservedWalk, CheckpointError> {
    walk_with(root, boundary, ignore, budgets, Some(options), true)
}

fn walk_with<D: DirHandle + Sync>(
    root: &RootedDir<D>,
    boundary: &Boundary,
    ignore: &IgnoreSet,
    budgets: WalkBudgets,
    observe: Option<ObserveOptions<'_>>,
    strict: bool,
) -> Result<ObservedWalk, CheckpointError> {
    let mut walker = Walker {
        root,
        ignore,
        boundary,
        budgets,
        visited: 0,
        path_bytes: 0,
        out: ObservedWalk::default(),
        protection: Protection::new(boundary, observe.map_or(&[], |o| o.extra_protected_names)),
        observe,
        mounts: HashSet::new(),
        table_unreadable: false,
    };
    match checkpoint_fs::mounts::nested_mounts(&boundary.root) {
        Ok(found) => walker.mounts = found.into_iter().collect(),
        Err(err) if walker.observe.is_some() => walker.out.unreadable.push(UnreadableRow {
            path: ".".to_string(),
            code: format!("mount-table-unreadable: {err}"),
        }),
        // A capture that only READS (a save) goes on without the table: the
        // kernel's own refusal to cross a mount, the mount-root attribute and
        // the device still keep a mount out, except a bind mount of this very
        // filesystem where the kernel lacks both. It says so (the notice).
        Err(err) if !strict => {
            walker.table_unreadable = true;
            walker.out.walk.mount_table_unreadable = Some(err.to_string());
        }
        Err(err) => {
            return Err(refusal(
                "files/mount-table-unreadable",
                format!(
                    "the mount table could not be read ({err}), so the capture cannot tell \
                     which directories are mount points whose contents are not this tree's"
                ),
                JsonObject::from([("cause", JsonValue::from(err.to_string()))]),
            ))
        }
    }
    let root_dir = match root.walk_root() {
        Ok(handle) => handle,
        Err(err) => {
            let err = walker.map_list_error(None, err);
            walker.tolerate(".", err)?;
            return Ok(walker.out);
        }
    };
    walker.walk_dir(&root_dir, None, 0)?;
    drop(root_dir);
    walker
        .out
        .walk
        .entries
        .sort_unstable_by(|a, b| utf16_code_unit_cmp(&a.path, &b.path));
    walker
        .out
        .walk
        .skipped
        .sort_unstable_by(|a, b| utf16_code_unit_cmp(&a.path, &b.path));
    walker
        .out
        .walk
        .mounts
        .sort_unstable_by(|a, b| utf16_code_unit_cmp(a, b));
    walker
        .out
        .unreadable
        .sort_unstable_by(|a, b| utf16_code_unit_cmp(&a.path, &b.path));
    Ok(walker.out)
}

/// The most path text a walk will hold, a bound on memory that does not
/// depend on how long the individual paths are.
const MAX_PATH_BYTES: u64 = 1024 * 1024 * 1024;

/// One directory's entry list is bounded, incrementally, at this many
/// entries: far past any real directory, small enough that a hostile one
/// cannot make the listing itself the memory problem.
const WALK_DIR_ENTRIES: ByteBudget = ByteBudget {
    role: "dir-entries",
    bytes: 1024 * 1024,
};

/// The capture boundary answered for ONE new directory entry, without
/// rebuilding any path. A walk never descends into a protected directory, so
/// only the entry's own name can newly be protected; what remains is
/// whether the entry IS a declared store or floor. Equivalent, for every
/// entry a walk can meet, to [`protected_boundary`] on the same relative
/// path (a unit test pins the equivalence).
struct Protection<'a> {
    /// The whole root lies inside the store or a floor: nothing is data.
    everything: bool,
    /// The store's / floors' paths relative to the root, `/`-joined, when
    /// they lie beneath it.
    store: Option<String>,
    floors: Vec<String>,
    extra_names: &'a [&'a str],
}

impl<'a> Protection<'a> {
    fn new(boundary: &Boundary, extra_names: &'a [&'a str]) -> Self {
        let relative = |dir: &Path| -> Option<String> {
            let rest = dir.strip_prefix(&boundary.root).ok()?;
            let parts: Vec<_> = rest
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            Some(parts.join("/"))
        };
        let mut everything = false;
        let mut store = None;
        if let Some(path) = &boundary.store_root {
            if is_inside_dir(path, &boundary.root) {
                everything = true;
            } else {
                store = relative(path);
            }
        }
        let mut floors = Vec::new();
        for path in &boundary.floor_paths {
            if is_inside_dir(path, &boundary.root) {
                everything = true;
            } else if let Some(rel) = relative(path) {
                floors.push(rel);
            }
        }
        Protection {
            everything,
            store,
            floors,
            extra_names,
        }
    }

    fn covers(dir_rel: &str, rel: &str) -> bool {
        rel == dir_rel
            || (rel.len() > dir_rel.len()
                && rel.starts_with(dir_rel)
                && rel.as_bytes()[dir_rel.len()] == b'/')
    }

    /// Is the entry `name`, at relative path `rel`, protected?
    fn protects(&self, name: &str, rel: &str) -> bool {
        self.everything
            || rel == WORKSPACE_MARKER
            || VCS_METADATA_NAMES.contains(&name)
            || self.extra_names.contains(&name)
            || self.store.as_deref().is_some_and(|s| Self::covers(s, rel))
            || self.floors.iter().any(|f| Self::covers(f, rel))
    }
}

struct Walker<'a, D: DirHandle + Sync> {
    root: &'a RootedDir<D>,
    ignore: &'a IgnoreSet,
    boundary: &'a Boundary,
    budgets: WalkBudgets,
    visited: u64,
    path_bytes: u64,
    out: ObservedWalk,
    /// `Some` for an observing walk: unreadable paths are recorded instead
    /// of refusing, and ignored/protected paths are reported.
    observe: Option<ObserveOptions<'a>>,
    protection: Protection<'a>,
    /// Mount points beneath the root, from the kernel's table, relative.
    mounts: HashSet<String>,
    /// The table could not be read and the walk went on without it: every
    /// directory is also checked by attribute and device.
    table_unreadable: bool,
}

impl<D: DirHandle + Sync> Walker<'_, D> {
    /// An observing walk records a read failure and carries on; a capture
    /// walk (and any budget refusal, which is not a read failure) returns it.
    fn tolerate(&mut self, path: &str, err: CheckpointError) -> Result<(), CheckpointError> {
        let read_failure = err.code == "files/unreadable-directory" || !err.code.contains('/');
        if self.observe.is_none() || !read_failure {
            return Err(err);
        }
        let code = err
            .detail
            .get("code")
            .and_then(JsonValue::as_str)
            .unwrap_or(err.code)
            .to_string();
        self.out.unreadable.push(UnreadableRow {
            path: path.to_string(),
            code,
        });
        Ok(())
    }

    /// The path as the operator wrote it, or the root itself when the walk
    /// failed at the top.
    fn describe(&self, prefix: Option<&str>) -> String {
        match prefix {
            None => format!("{} (the capture root itself)", self.boundary.root.display()),
            Some(rel) => rel.to_string(),
        }
    }

    /// A name the cross-platform validator refuses (trailing dot/space,
    /// colon, reserved device shape — legal on Linux but not portable across
    /// the engine) refuses the capture loudly, naming the path and the
    /// `.ckptignore` line that leaves it out, rather than being silently
    /// dropped or captured unportably. Every rel this walker builds is
    /// checked here, one new component at a time, before it reaches any
    /// syscall.
    fn check_name(&self, rel: &str, name: &str, depth: usize) -> Result<(), CheckpointError> {
        match checkpoint_fs::validate_child_name(rel, name, depth) {
            Ok(()) => Ok(()),
            Err(e) => Err(invalid_name(
                rel,
                format!(
                    "its name cannot be represented as a portable checkpoint path ({})",
                    e.message
                ),
            )),
        }
    }

    /// Enumerate one directory through its open handle. An unreadable
    /// listing refuses the WHOLE capture: a
    /// partial capture that skipped what it could not read would be a
    /// manifest claiming authority over a tree it never saw. The
    /// per-directory cardinality budget ([`WALK_DIR_ENTRIES`]) propagates
    /// unchanged — it already names role/limit.
    fn list(&self, dir: &D, prefix: Option<&str>) -> Result<Vec<DirEntryInfo>, CheckpointError> {
        self.root
            .walk_list(dir, prefix.unwrap_or("<root>"), WALK_DIR_ENTRIES)
            .map_err(|e| self.map_list_error(prefix, e))
    }

    /// The refusal a directory that cannot be opened or listed becomes.
    fn map_list_error(&self, prefix: Option<&str>, e: CheckpointError) -> CheckpointError {
        if e.code == "fs/budget-exceeded" || e.code == "fs/path-invalid" {
            return e;
        }
        let described = self.describe(prefix);
        let cause = e.message.clone();
        refusal(
            "files/unreadable-directory",
            format!(
                "cannot read the directory {described} ({code}); a capture must see the \
                 whole tree to claim authority over it, so it refuses rather than \
                 recording a manifest it knows is short — exclude that path in {REMEDY} \
                 if it does not belong in the checkpoint, or make it readable",
                code = e.code
            ),
            JsonObject::from([
                ("path", JsonValue::from(described)),
                ("code", JsonValue::from(e.code)),
                ("remedy", JsonValue::from(REMEDY)),
                ("cause", JsonValue::from(cause)),
            ]),
        )
    }

    /// A path that existed at listing time and is gone by lstat/readlink
    /// time. It is a typed error (not a raw errno) naming the path.
    fn absent_race(&self, rel: &str) -> CheckpointError {
        use std::io;
        CheckpointError::io(
            io::Error::from_raw_os_error(2), // ENOENT
            format!("{rel:?} vanished while the capture was walking"),
            JsonObject::from([("path", JsonValue::from(rel))]),
        )
    }

    fn entries_refusal(&self, prefix: Option<&str>) -> CheckpointError {
        let described = self.describe(prefix);
        let limit = self.budgets.max_entries;
        refusal(
            "files/walk-budget-exceeded",
            format!(
                "the walk examined more than {limit} entries (at {described:?}) and refuses \
                 rather than capturing a tree it cannot bound; exclude large subtrees \
                 in {REMEDY}"
            ),
            JsonObject::from([
                ("resource", JsonValue::from("entries")),
                ("path", JsonValue::from(described)),
                (
                    "counted",
                    JsonValue::from(i64::try_from(self.visited).unwrap_or(i64::MAX)),
                ),
                (
                    "limit",
                    JsonValue::from(i64::try_from(limit).unwrap_or(i64::MAX)),
                ),
                ("remedy", JsonValue::from(REMEDY)),
            ]),
        )
    }

    fn path_bytes_refusal(&self, prefix: Option<&str>) -> CheckpointError {
        let described = self.describe(prefix);
        refusal(
            "files/walk-budget-exceeded",
            format!(
                "the walk holds more than {MAX_PATH_BYTES} bytes of path names (at \
                 {described:?}) and refuses rather than capturing a tree it cannot bound; \
                 exclude large subtrees in {REMEDY}"
            ),
            JsonObject::from([
                ("resource", JsonValue::from("path-bytes")),
                ("path", JsonValue::from(described)),
                (
                    "counted",
                    JsonValue::from(i64::try_from(self.path_bytes).unwrap_or(i64::MAX)),
                ),
                (
                    "limit",
                    JsonValue::from(i64::try_from(MAX_PATH_BYTES).unwrap_or(i64::MAX)),
                ),
                ("remedy", JsonValue::from(REMEDY)),
            ]),
        )
    }

    fn walk_dir(
        &mut self,
        dir: &D,
        prefix: Option<&str>,
        depth: usize,
    ) -> Result<(), CheckpointError> {
        let listing = match self.list(dir, prefix) {
            Ok(listing) => listing,
            Err(err) => return self.tolerate(prefix.unwrap_or("."), err),
        };
        let name_at = prefix.map_or(0, |p| p.len() + 1);
        for info in listing {
            self.visited += 1;
            if self.visited > self.budgets.max_entries {
                return Err(self.entries_refusal(prefix));
            }
            let join = |name: &str| {
                let mut rel = String::with_capacity(name_at + name.len());
                if let Some(prefix) = prefix {
                    rel.push_str(prefix);
                    rel.push('/');
                }
                rel.push_str(name);
                rel
            };
            let Some(name) = info.name.to_str() else {
                if self.observe.is_some() {
                    let lossy = info.name.to_string_lossy();
                    self.out.unreadable.push(UnreadableRow {
                        path: join(&lossy),
                        code: "invalid-name".to_string(),
                    });
                    continue;
                }
                // A capture matches the boundary and the ignore rules
                // against the name with each invalid byte escaped as `\xNN`
                // (a backslash is never in a portable name, so a valid name
                // never spells one), so `.ckptignore` can leave it out.
                let escaped = escape_name(&info.name);
                let rel = join(&escaped);
                if self.protection.protects(&escaped, &rel) || is_ignored(&rel, self.ignore) {
                    continue;
                }
                return Err(invalid_name(
                    &rel,
                    "its name is not valid UTF-8 (the invalid bytes are shown as \\xNN); \
                     ckpt records paths as text and cannot claim it"
                        .to_string(),
                ));
            };
            let rel = join(name);
            // An observing walk checks the name first: it feeds `ws reclaim`,
            // which deletes ignored roots by path, so a name the engine
            // cannot represent stays an unreadable row there (cannot tell)
            // rather than becoming an ignored root a delete would have to
            // name.
            if self.observe.is_some() {
                if let Err(err) = self.check_name(&rel, name, depth) {
                    self.tolerate(&rel, err)?;
                    continue;
                }
            }
            // CHECKED BEFORE THE IGNORE SET, DELIBERATELY
            // a `.ckptignore` negation must not
            // be able to pull a protected path back into the capture.
            if self.protection.protects(name, &rel) {
                if self.observe.is_some() {
                    self.out.protected.push(rel);
                }
                continue;
            }
            if is_ignored(&rel, self.ignore) {
                if self.observe.is_some() {
                    self.out.ignored.push(PrunedRow {
                        path: rel,
                        kind: info.kind,
                    });
                }
                continue;
            }
            // A capture checks the name only AFTER the ignore rules, so a
            // path `.ckptignore` leaves out is never refused for its name —
            // the refusal's own remedy is that ignore line.
            if self.observe.is_none() {
                self.check_name(&rel, name, depth)?;
            }
            // A mount point of any kind (a file bind-mounted over a file
            // included) is somebody else's data: named, never entered or read.
            if !self.mounts.is_empty() && self.mounts.contains(&rel) {
                self.out.walk.mounts.push(rel);
                continue;
            }
            self.path_bytes += rel.len() as u64;
            if self.path_bytes > MAX_PATH_BYTES {
                return Err(self.path_bytes_refusal(prefix));
            }
            self.classify(dir, rel, name_at, info.kind, depth)?;
        }
        Ok(())
    }

    fn classify(
        &mut self,
        dir: &D,
        rel: String,
        name_at: usize,
        dirent_kind: EntryKind,
        depth: usize,
    ) -> Result<(), CheckpointError> {
        match dirent_kind {
            EntryKind::Symlink => self.record_link(dir, rel, name_at)?,
            EntryKind::Dir => self.descend(dir, &rel, name_at, depth)?,
            EntryKind::File => {
                // ONE statx relative to the directory handle: the size,
                // mode and stat-cache tuple of the file, no open.
                match self.root.walk_metadata(dir, &rel[name_at..], &rel) {
                    Ok(Some(meta)) => self.push_file(rel, meta),
                    Ok(None) => {
                        let err = self.absent_race(&rel);
                        return self.tolerate(&rel, err);
                    }
                    Err(err) => return self.tolerate(&rel, err),
                }
            }
            EntryKind::Unknown | EntryKind::Other => {
                // Refine through lstat for DT_UNKNOWN dirents: the cheap
                // type may be a lie or a guess; lstat decides, and races
                // surface as ENOENT-shaped typed errors.
                let meta = match self.root.walk_metadata(dir, &rel[name_at..], &rel) {
                    Ok(Some(meta)) => meta,
                    Ok(None) => {
                        let err = self.absent_race(&rel);
                        return self.tolerate(&rel, err);
                    }
                    Err(err) => return self.tolerate(&rel, err),
                };
                match meta.kind {
                    EntryKind::File => self.push_file(rel, meta),
                    EntryKind::Symlink => self.record_link(dir, rel, name_at)?,
                    EntryKind::Dir => self.descend(dir, &rel, name_at, depth)?,
                    EntryKind::Other => self.out.walk.skipped.push(SkippedRow {
                        path: rel,
                        kind: meta
                            .special
                            .map(|k| k.describe())
                            .unwrap_or("unknown")
                            .to_string(),
                    }),
                    EntryKind::Unknown => self.out.walk.skipped.push(SkippedRow {
                        path: rel,
                        kind: "unknown".to_string(),
                    }),
                }
            }
        }
        Ok(())
    }

    /// Links FIRST, never followed. A target
    /// escaping the root is recorded verbatim as data.
    fn record_link(&mut self, dir: &D, rel: String, name_at: usize) -> Result<(), CheckpointError> {
        let target = match self.root.walk_read_link(dir, &rel[name_at..], &rel) {
            Ok(Some(target)) => target,
            Ok(None) => {
                let err = self.absent_race(&rel);
                return self.tolerate(&rel, err);
            }
            Err(err) => return self.tolerate(&rel, err),
        };
        self.out.walk.entries.push(WalkedEntry {
            path: rel,
            kind: WalkEntryKind::Link { target },
            stamp: None,
        });
        Ok(())
    }

    fn push_file(&mut self, rel: String, meta: checkpoint_fs::EntryMeta) {
        // Reuse THIS lstat as a metadata observation; content readers still
        // inspect and hash files through the rooted authority.
        let stamp = meta
            .facts
            .and_then(|facts| StatStamp::from_facts(meta.len, &facts));
        self.out.walk.entries.push(WalkedEntry {
            path: rel,
            kind: WalkEntryKind::File {
                size: meta.len,
                mode: meta.mode.map(|m| m & checkpoint_fs::MODE_MASK),
            },
            stamp,
        });
    }

    fn descend(
        &mut self,
        dir: &D,
        rel: &str,
        name_at: usize,
        depth: usize,
    ) -> Result<(), CheckpointError> {
        if depth >= self.budgets.max_depth {
            return Err(refusal(
                "files/walk-budget-exceeded",
                format!(
                    "the walk descended past {} directories deep (at {rel:?}) and refuses \
                     rather than recursing without bound; exclude deep subtrees in {REMEDY}",
                    self.budgets.max_depth
                ),
                JsonObject::from([
                    ("resource", JsonValue::from("depth")),
                    ("path", JsonValue::from(rel)),
                    ("limit", JsonValue::from(self.budgets.max_depth as i64)),
                    ("remedy", JsonValue::from(REMEDY)),
                ]),
            ));
        }
        let child = match self.root.walk_open_dir_no_xdev(dir, &rel[name_at..], rel) {
            Ok(Some(child)) => child,
            // The kernel refused to cross into a mount that the table did
            // not list (it appeared after the table was read).
            Err(e) if e.code == "fs/mount-boundary" => {
                self.out.walk.mounts.push(rel.to_string());
                return Ok(());
            }
            // The directory vanished between its parent's listing and this
            // open: this is a typed IO error, not a raw ENOENT.
            Ok(None) => {
                let err = self.absent_race(rel);
                return self.tolerate(rel, err);
            }
            Err(e) => {
                let err = self.map_list_error(Some(rel), e);
                return self.tolerate(rel, err);
            }
        };
        if self.table_unreadable {
            // Without the table, ask each directory: the kernel's mount-root
            // attribute, then the device against its parent's.
            let name = &rel[name_at..];
            let attr = dir
                .child_is_mount_root(std::ffi::OsStr::new(name))
                .ok()
                .flatten();
            let other_device = match (dir.identity(), child.identity()) {
                (Ok(parent), Ok(here)) => parent.device != here.device,
                _ => false,
            };
            if attr == Some(true) || other_device {
                self.out.walk.mounts.push(rel.to_string());
                return Ok(());
            }
        }
        self.walk_dir(&child, Some(rel), depth + 1)
    }
}

/// A name that is not valid UTF-8, as text: valid runs kept, each invalid
/// byte written `\xNN` (lowercase hex). On Windows the bytes are the
/// platform's WTF-8 spelling, so an unpaired surrogate shows as three.
fn escape_name(name: &std::ffi::OsStr) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for chunk in name.as_encoded_bytes().utf8_chunks() {
        out.push_str(chunk.valid());
        for byte in chunk.invalid() {
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out
}

/// The refusal for an entry whose name a checkpoint cannot record: it names
/// the exact path and the `.ckptignore` line that leaves it out.
fn invalid_name(path: &str, cause: String) -> CheckpointError {
    let line = crate::ignore::exact_ignore_line(path);
    refusal(
        "files/unreadable-directory",
        format!(
            "cannot capture \"{path}\" (invalid-name): {cause}; a capture must see the whole \
             tree to claim authority over it, so it refuses rather than recording a manifest \
             it knows is short — add the line \"{line}\" to {REMEDY} if it does not belong \
             in the checkpoint, or rename it"
        ),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("code", JsonValue::from("invalid-name")),
            ("remedy", JsonValue::from(REMEDY)),
            ("pattern", JsonValue::from(line)),
            ("cause", JsonValue::from(cause)),
        ]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-entry matcher must say what the general function says for
    /// every entry a walk can meet (one whose ancestors were not protected).
    #[test]
    fn per_entry_protection_agrees_with_the_boundary_function() {
        let root = if cfg!(windows) {
            "C:\\work\\proj"
        } else {
            "/work/proj"
        };
        let join = |parts: &[&str]| -> PathBuf {
            let mut p = PathBuf::from(root);
            p.extend(parts);
            p
        };
        let parent = PathBuf::from(root).parent().unwrap().to_path_buf();
        let boundaries = vec![
            Boundary::new(root),
            Boundary::new(root).with_store_root(join(&[".checkpoints"])),
            Boundary::new(root).with_store_root(join(&["deep", "store"])),
            Boundary::new(root).with_store_root(parent.join("elsewhere")),
            Boundary::new(root).with_store_root(parent),
            Boundary::new(root).with_store_root(PathBuf::from(root)),
            Boundary::new(root).with_floor_paths(vec![join(&["floor.json"]), join(&["a", "fl"])]),
            Boundary::new(root)
                .with_store_root(join(&[".checkpoints"]))
                .with_floor_paths(vec![join(&["state"])]),
        ];
        let rels = [
            "a",
            "a/fl",
            "a/b",
            ".checkpoints",
            "deep",
            "deep/store",
            "deep/store2",
            "deep/other",
            "floor.json",
            "floor.json2",
            "state",
            "states",
            "x/.git",
            "x/.jj",
            ".sl",
            ".checkpoint-workspace",
            "x/.checkpoint-workspace",
            "x/y/.sl",
            "plain/file.txt",
        ];
        for boundary in &boundaries {
            let protection = Protection::new(boundary, &[]);
            for rel in rels {
                // Only entries whose ancestors are unprotected are ever met.
                let mut ancestors_clear = true;
                let mut at = String::new();
                for (i, segment) in rel.split('/').enumerate() {
                    if i > 0 {
                        at.push('/');
                    }
                    at.push_str(segment);
                    let general = protected_boundary(boundary, &at).is_some();
                    if at.len() == rel.len() {
                        if ancestors_clear {
                            assert_eq!(
                                protection.protects(segment, &at),
                                general,
                                "{rel} under {boundary:?}"
                            );
                        }
                    } else if general {
                        ancestors_clear = false;
                    }
                }
            }
        }
    }
}
