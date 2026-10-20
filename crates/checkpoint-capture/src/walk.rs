//! The bounded recursive walk — port of `walkTree`
//! (`packages/checkpoint-engine/src/files-lane.mjs:180-236`) through the
//! [`checkpoint_fs::RootedDir`] rooted authority, plus the two conductor
//! corrections pinned in `rust-campaign/GATE2-INTERFACES.md`:
//!
//! - **boundary BEFORE ignore** (`files-lane.mjs:210-218`): a candidate
//!   inside the declared store root ("checkpoint-store"), inside a declared
//!   floor path ("state-lane-floor"), or under any `.git` segment is
//!   excluded from the walk before `.ckptignore` is consulted — a user
//!   negation cannot pull a protected path back in.
//! - links are recorded AS LINKS (`{path, kind:"link", target}`) and never
//!   followed (`:219-221`); directories recurse WITHOUT emitting dir rows;
//!   files carry `{path, kind:"file", size, mode}` where mode is `Some`
//!   only where the platform observes POSIX modes (win32: `None`, the JS
//!   field-omitted shape); special types are named into `skipped`
//!   (`:227-254`).
//! - an unreadable directory refuses the WHOLE capture
//!   (`files/unreadable-directory`, detail `{path, code, remedy}` naming
//!   `.ckptignore`, `:184-209`) — nothing is swallowed, no partial
//!   manifest is invented.
//! - budgets (conductor correction): explicit depth + total-entry ceilings;
//!   breach refuses `files/walk-budget-exceeded`. Valid small trees are
//!   unaffected.

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, RootedDir};

use crate::ignore::{is_ignored, IgnoreSet, IGNORE_FILE};
use crate::utf16_code_unit_cmp;

/// The remedy every walk refusal names: the user's own ignore file.
pub const REMEDY: &str = IGNORE_FILE;

/// Explicit walk ceilings (conductor correction — GATE2-INTERFACES §FILES
/// capture pins). Defaults align with the calibrated traversal roles of
/// `checkpoint-fs`: 512 depth = [`checkpoint_fs::MAX_PATH_COMPONENTS`],
/// 128 Ki entries = `ByteBudget::WALK_ENTRIES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkBudgets {
    pub max_depth: usize,
    pub max_entries: u64,
}

impl Default for WalkBudgets {
    fn default() -> Self {
        WalkBudgets {
            max_depth: 512,
            max_entries: 128 * 1024,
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
        /// (win32) — exactly the JS `observedMode` shape.
        mode: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkedEntry {
    pub path: String,
    pub kind: WalkEntryKind,
}

/// WHAT was skipped, not merely that something was (`specialKind`,
/// `files-lane.mjs:248-254`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRow {
    pub path: String,
    pub kind: String,
}

#[derive(Debug, Clone, Default)]
pub struct WalkOutput {
    pub entries: Vec<WalkedEntry>,
    pub skipped: Vec<SkippedRow>,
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
/// checked BEFORE the user's ignore set (`isProtectedPath`,
/// `files-lane.mjs:637-650`). All paths are normalized lexically at
/// construction — `path.resolve` semantics, NOT symlink resolution (the JS
/// never resolves symlinks here either).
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

/// Lexically resolve a path the way JS `path.resolve` does: absolutize
/// against cwd, collapse `.`/`..`/duplicate separators. NEVER touches the
/// filesystem (no symlink resolution) — mirroring the JS boundary math
/// exactly (`isInsideDir`, `files-lane.mjs:669-672`).
pub use checkpoint_fs::lexical_resolve;

/// Lexical containment (`isInsideDir`): answers true for the path ITSELF,
/// which is the ordinary case — a floor is usually a file.
pub fn is_inside_dir(dir: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(dir).is_ok()
}

/// Which boundary protects this relative path, if any? Order mirrors JS:
/// store root first, then floors, then the `.git` name scan over the
/// RELATIVE components (so a directory literally named `.git` anywhere in
/// the tree is protected, whatever its ancestors look like).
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
    for segment in rel.split('/') {
        if segment == ".git" {
            return Some(".git");
        }
    }
    None
}

fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for segment in rel.split('/') {
        p.push(segment);
    }
    p
}

/// Walk the whole tree rooted at the authority, honoring the ignore set and
/// the boundary, under explicit budgets. Returns entries + skipped, both
/// sorted by UTF-16 code-unit order of their paths (the pinned spelling of
/// the JS final `localeCompare` sorts).
pub fn walk_tree<D: DirHandle + Sync>(
    root: &RootedDir<D>,
    boundary: &Boundary,
    ignore: &IgnoreSet,
    budgets: WalkBudgets,
) -> Result<WalkOutput, CheckpointError> {
    walk_with(root, boundary, ignore, budgets, None).map(|observed| observed.walk)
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
    walk_with(root, boundary, ignore, budgets, Some(options))
}

fn walk_with<D: DirHandle + Sync>(
    root: &RootedDir<D>,
    boundary: &Boundary,
    ignore: &IgnoreSet,
    budgets: WalkBudgets,
    observe: Option<ObserveOptions<'_>>,
) -> Result<ObservedWalk, CheckpointError> {
    let mut walker = Walker {
        root,
        ignore,
        boundary,
        budgets,
        visited: 0,
        out: ObservedWalk::default(),
        pending_files: Vec::new(),
        observe,
    };
    walker.walk_dir(None, 0)?;
    walker.resolve_pending_files()?;
    walker
        .out
        .walk
        .entries
        .sort_by(|a, b| utf16_code_unit_cmp(&a.path, &b.path));
    walker
        .out
        .walk
        .skipped
        .sort_by(|a, b| utf16_code_unit_cmp(&a.path, &b.path));
    walker
        .out
        .unreadable
        .sort_by(|a, b| utf16_code_unit_cmp(&a.path, &b.path));
    Ok(walker.out)
}

struct Walker<'a, D: DirHandle + Sync> {
    root: &'a RootedDir<D>,
    ignore: &'a IgnoreSet,
    boundary: &'a Boundary,
    budgets: WalkBudgets,
    visited: u64,
    out: ObservedWalk,
    /// `Some` for an observing walk: unreadable paths are recorded instead
    /// of refusing, and ignored/protected paths are reported.
    observe: Option<ObserveOptions<'a>>,
    /// Regular files whose lstat is deferred: each rooted lstat re-opens
    /// every path component, so they are issued together after the walk on
    /// a bounded pool of threads instead of one at a time.
    pending_files: Vec<String>,
}

impl<D: DirHandle + Sync> Walker<'_, D> {
    /// Resolve the deferred file lstats in parallel, deterministically: the
    /// first failure in discovery order is the one reported.
    fn resolve_pending_files(&mut self) -> Result<(), CheckpointError> {
        let pending = std::mem::take(&mut self.pending_files);
        let root = self.root;
        let metas = crate::stat_cache::run_ordered(
            &pending,
            crate::stat_cache::default_threads(),
            |_, rel| root.metadata(rel),
        );
        for (rel, meta) in pending.iter().zip(metas) {
            let meta = match meta {
                Ok(Some(meta)) => meta,
                Ok(None) => {
                    let err = self.absent_race(rel);
                    self.tolerate(rel, err)?;
                    continue;
                }
                Err(err) => {
                    self.tolerate(rel, err)?;
                    continue;
                }
            };
            self.push_file(rel, meta);
        }
        Ok(())
    }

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

    /// Protected by the capture boundary, or (observing walks only) by a
    /// name another tool owns.
    fn is_protected(&self, rel: &str) -> bool {
        if protected_boundary(self.boundary, rel).is_some() {
            return true;
        }
        self.observe.is_some_and(|options| {
            rel.split('/')
                .any(|segment| options.extra_protected_names.contains(&segment))
        })
    }

    /// The path as the operator wrote it, or the root itself when the walk
    /// failed at the top (`describeRel`, `files-lane.mjs:239-242`).
    fn describe(&self, prefix: Option<&str>) -> String {
        match prefix {
            None => format!("{} (the capture root itself)", self.boundary.root.display()),
            Some(rel) => rel.to_string(),
        }
    }

    /// Every rel this walker constructs must be a valid engine path before
    /// it reaches any syscall. A readdir NAME the cross-platform validator
    /// refuses (trailing dot/space, colon, reserved device shape — legal on
    /// Linux but not portable across the engine) refuses the capture loudly
    /// with the same remedy as an unreadable entry, rather than being
    /// silently dropped or captured unportably.
    fn check_rel(&self, rel: &str) -> Result<(), CheckpointError> {
        match checkpoint_fs::validate_rel_path(rel) {
            Ok(_) => Ok(()),
            Err(e) => Err(self.unreadable_entry(
                rel,
                "invalid-name",
                format!(
                    "its name cannot be represented as a portable checkpoint path ({})",
                    e.message
                ),
            )),
        }
    }

    fn unreadable_entry(&self, path: &str, code: &str, cause: String) -> CheckpointError {
        refusal(
            "files/unreadable-directory",
            format!(
                "cannot read the directory entry {path:?} ({code}); a capture must see the \
                 whole tree to claim authority over it, so it refuses rather than recording a \
                 manifest it knows is short — exclude that path in {REMEDY} if it does not \
                 belong in the checkpoint, or make it readable"
            ),
            JsonObject::from([
                ("path", JsonValue::from(path)),
                ("code", JsonValue::from(code)),
                ("remedy", JsonValue::from(REMEDY)),
                ("cause", JsonValue::from(cause)),
            ]),
        )
    }

    /// Enumerate one directory. An unreadable listing refuses the WHOLE
    /// capture (`files-lane.mjs:184-209`): a partial capture that skipped
    /// what it could not read would be a manifest claiming authority over a
    /// tree it never saw. The per-directory cardinality budget
    /// ([`ByteBudget::DIR_ENTRIES`]) propagates unchanged — it already names
    /// role/limit.
    fn list(&self, prefix: Option<&str>) -> Result<Vec<DirEntryInfo>, CheckpointError> {
        let listed = match prefix {
            None => self.root.root_entries().map(Some),
            Some(rel) => self.root.read_dir_bounded(rel, ByteBudget::DIR_ENTRIES),
        };
        match listed {
            Ok(Some(entries)) => Ok(entries),
            // The directory vanished between its parent's listing and this
            // enumeration: JS's readdir throws raw ENOENT and kills the
            // capture (`:183-209`) — parity, via the typed IO shape.
            Ok(None) => Err(self.absent_race(&self.describe(prefix))),
            Err(e) if e.code == "fs/budget-exceeded" || e.code == "fs/path-invalid" => Err(e),
            Err(e) => {
                let described = self.describe(prefix);
                let cause = e.message.clone();
                Err(refusal(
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
                ))
            }
        }
    }

    /// A path that existed at listing time and is gone by lstat/readlink
    /// time. The JS walk's unguarded `lstat`/`readlink` throw the raw errno
    /// and abort the capture; this is the typed equivalent (C8).
    fn absent_race(&self, rel: &str) -> CheckpointError {
        use std::io;
        CheckpointError::io(
            io::Error::from_raw_os_error(2), // ENOENT
            format!("{rel:?} vanished while the capture was walking"),
            JsonObject::from([("path", JsonValue::from(rel))]),
        )
    }

    fn walk_dir(&mut self, prefix: Option<&str>, depth: usize) -> Result<(), CheckpointError> {
        let listing = match self.list(prefix) {
            Ok(listing) => listing,
            Err(err) => return self.tolerate(prefix.unwrap_or("."), err),
        };
        for info in listing {
            self.visited += 1;
            if self.visited > self.budgets.max_entries {
                let described = self.describe(prefix);
                return Err(refusal(
                    "files/walk-budget-exceeded",
                    format!(
                        "the walk examined more than {} entries (at {described:?}) and refuses \
                         rather than capturing a tree it cannot bound; exclude large subtrees \
                         in {REMEDY}",
                        self.budgets.max_entries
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
                            JsonValue::from(
                                i64::try_from(self.budgets.max_entries).unwrap_or(i64::MAX),
                            ),
                        ),
                        ("remedy", JsonValue::from(REMEDY)),
                    ]),
                ));
            }
            let Some(name) = info.name.to_str() else {
                if self.observe.is_some() {
                    let lossy = info.name.to_string_lossy();
                    let path = match prefix {
                        None => lossy.into_owned(),
                        Some(prefix) => format!("{prefix}/{lossy}"),
                    };
                    self.out.unreadable.push(UnreadableRow {
                        path,
                        code: "invalid-name".to_string(),
                    });
                    continue;
                }
                return Err(refusal(
                    "files/unreadable-directory",
                    "a directory entry has a non-UTF-8 name; the engine's path model is text \
                     and cannot claim it",
                    JsonObject::from([
                        ("path", JsonValue::from(self.describe(prefix))),
                        ("code", JsonValue::from("invalid-name")),
                        ("remedy", JsonValue::from(REMEDY)),
                    ]),
                ));
            };
            let rel = match prefix {
                None => name.to_string(),
                Some(prefix) => format!("{prefix}/{name}"),
            };
            if let Err(err) = self.check_rel(&rel) {
                self.tolerate(&rel, err)?;
                continue;
            }
            // CHECKED BEFORE THE IGNORE SET, DELIBERATELY
            // (files-lane.mjs:210-218): a `.ckptignore` negation must not
            // be able to pull a protected path back into the capture.
            if self.is_protected(&rel) {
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
            self.classify(&rel, info.kind, depth)?;
        }
        Ok(())
    }

    fn classify(
        &mut self,
        rel: &str,
        dirent_kind: EntryKind,
        depth: usize,
    ) -> Result<(), CheckpointError> {
        match dirent_kind {
            EntryKind::Symlink => {
                // Links FIRST, never followed (files-lane.mjs:219-221). A
                // target escaping the root is recorded verbatim as data.
                match self.link_target(rel) {
                    Ok(target) => self.out.walk.entries.push(WalkedEntry {
                        path: rel.to_string(),
                        kind: WalkEntryKind::Link { target },
                    }),
                    Err(err) => self.tolerate(rel, err)?,
                }
            }
            EntryKind::Dir => self.descend(rel, depth)?,
            EntryKind::File => self.pending_files.push(rel.to_string()),
            EntryKind::Unknown | EntryKind::Other => {
                // Refine through lstat exactly where Node falls back for
                // DT_UNKNOWN dirents: the cheap type may be a lie or a
                // guess; lstat decides, and races surface as ENOENT-shaped
                // typed errors (the JS lstat at :232 throws raw, killing
                // the capture — parity).
                let meta = match self.root.metadata(rel) {
                    Ok(Some(meta)) => meta,
                    Ok(None) => {
                        let err = self.absent_race(rel);
                        return self.tolerate(rel, err);
                    }
                    Err(err) => return self.tolerate(rel, err),
                };
                match meta.kind {
                    EntryKind::File => self.push_file(rel, meta),
                    EntryKind::Symlink => match self.link_target(rel) {
                        Ok(target) => self.out.walk.entries.push(WalkedEntry {
                            path: rel.to_string(),
                            kind: WalkEntryKind::Link { target },
                        }),
                        Err(err) => self.tolerate(rel, err)?,
                    },
                    EntryKind::Dir => self.descend(rel, depth)?,
                    EntryKind::Other => self.out.walk.skipped.push(SkippedRow {
                        path: rel.to_string(),
                        kind: meta
                            .special
                            .map(|k| k.describe())
                            .unwrap_or("unknown")
                            .to_string(),
                    }),
                    EntryKind::Unknown => self.out.walk.skipped.push(SkippedRow {
                        path: rel.to_string(),
                        kind: "unknown".to_string(),
                    }),
                }
            }
        }
        Ok(())
    }

    fn link_target(&self, rel: &str) -> Result<String, CheckpointError> {
        self.root
            .symlink_target(rel)?
            .ok_or_else(|| self.absent_race(rel))
    }

    fn push_file(&mut self, rel: &str, meta: checkpoint_fs::EntryMeta) {
        self.out.walk.entries.push(WalkedEntry {
            path: rel.to_string(),
            kind: WalkEntryKind::File {
                size: meta.len,
                mode: meta.mode.map(|m| m & checkpoint_fs::MODE_MASK),
            },
        });
    }

    fn descend(&mut self, rel: &str, depth: usize) -> Result<(), CheckpointError> {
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
        self.walk_dir(Some(rel), depth + 1)
    }
}
