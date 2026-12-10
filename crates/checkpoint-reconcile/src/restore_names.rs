//! Resolve the on-disk spelling selected by a non-APFS restore.

use std::collections::{HashMap, HashSet};

use checkpoint_format::{error::refusal, CheckpointError, ErrorKind, JsonObject, JsonValue};
use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, EntryMeta, PlatformRootedDir};

use crate::LiveTreeAuthority;

const LIST_BUDGET: ByteBudget = ByteBudget::custom("dir-entries", 1024 * 1024);

pub(crate) struct NameResolver<'a> {
    authority: &'a LiveTreeAuthority,
    listings: HashMap<String, Option<DirListing>>,
}

pub(crate) struct ResolvedPath {
    pub path: String,
    pub kind: Option<EntryKind>,
    pub folded: bool,
}

impl<'a> NameResolver<'a> {
    pub fn new(authority: &'a LiveTreeAuthority) -> Self {
        Self {
            authority,
            listings: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.listings.clear();
    }

    pub fn resolve(&mut self, rel: &str) -> Result<ResolvedPath, CheckpointError> {
        self.resolve_inner(rel, None, false)
    }

    pub fn resolve_for_scope(&mut self, rel: &str) -> Result<ResolvedPath, CheckpointError> {
        self.resolve_inner(rel, None, true)
    }

    /// Whether `path` and `other` both resolve, as `kind`, to the same listed
    /// entry. A fold match alone is not enough: on vfat `k` and the Kelvin
    /// sign share a coarse fold yet are two files. Any doubt counts as no.
    pub fn same_entry(&mut self, path: &str, other: &str, kind: EntryKind) -> bool {
        let mut listed = |rel| {
            let resolved = self.resolve(rel).ok()?;
            let found = match resolved.kind {
                Some(found) => found,
                None => {
                    metadata(self.authority.rooted(), &resolved.path)
                        .ok()??
                        .kind
                }
            };
            (found == kind).then_some(resolved.path)
        };
        listed(path).is_some_and(|left| listed(other).as_ref() == Some(&left))
    }

    /// Pretend `parent` lists only `names` (all files), so a hard link left
    /// out of the listing stands in for a folding volume's alias.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn list_only_for_test(&mut self, parent: &str, names: &[&str]) {
        let raw = names
            .iter()
            .map(|name| DirEntryInfo {
                name: (*name).into(),
                kind: EntryKind::File,
            })
            .collect();
        self.listings
            .insert(parent.to_string(), Some(DirListing::from_raw(raw)));
    }

    pub fn resolve_for_write(
        &mut self,
        rel: &str,
        doomed: &HashSet<&str>,
    ) -> Result<ResolvedPath, CheckpointError> {
        self.resolve_inner(rel, Some(doomed), false)
    }

    fn resolve_inner(
        &mut self,
        rel: &str,
        doomed: Option<&HashSet<&str>>,
        defer_io: bool,
    ) -> Result<ResolvedPath, CheckpointError> {
        let root = self.authority.rooted();
        let mut parent = String::new();
        let mut folded = false;
        let mut parts = rel.split('/').peekable();
        while let Some(part) = parts.next() {
            let names_fold = self.authority.dir_folds(&parent);
            folded |= names_fold;
            let requested = join_rel(&parent, part);
            if parts.peek().is_none() && (doomed.is_some() || !folded) {
                // `resolve_for_write` (`doomed.is_some()`) always records the
                // checkpoint's exact leaf inside the resolved parent directory,
                // because `durable_write_replacing` displaces any prior leaf
                // aside and publishes the leaf under the requested spelling.
                // An exact POSIX leaf also needs no rescue spelling probe.
                return Ok(ResolvedPath {
                    path: requested,
                    kind: None,
                    folded,
                });
            }
            let found = if names_fold {
                if !self.listings.contains_key(&parent) {
                    match load_listing(root, &parent) {
                        Ok(listing) => {
                            self.listings.insert(parent.clone(), listing);
                        }
                        Err(error) if defer_io && error.kind == ErrorKind::Io => {
                            return Ok(ResolvedPath {
                                path: join_remaining(&requested, parts),
                                kind: None,
                                folded,
                            });
                        }
                        Err(error) => return Err(error),
                    }
                }
                match self.listings.get_mut(&parent).and_then(Option::as_mut) {
                    Some(listing) => match listing.lookup(root, &parent, part) {
                        Ok(found) => found,
                        Err(error) if defer_io && error.kind == ErrorKind::Io => {
                            return Ok(ResolvedPath {
                                path: join_remaining(&requested, parts),
                                kind: None,
                                folded,
                            });
                        }
                        Err(error) => return Err(error),
                    },
                    None => None,
                }
            } else {
                match metadata(root, &requested) {
                    Ok(meta) => meta.map(|meta| (part.to_string(), meta.kind)),
                    Err(error) if defer_io && error.kind == ErrorKind::Io => {
                        return Ok(ResolvedPath {
                            path: join_remaining(&requested, parts),
                            kind: None,
                            folded,
                        });
                    }
                    Err(error) => return Err(error),
                }
            };
            let (next, kind) = match found {
                Some((name, kind)) => {
                    let actual = join_rel(&parent, &name);
                    let kind = if kind == EntryKind::Unknown {
                        match metadata(root, &actual) {
                            Ok(meta) => meta.map(|meta| meta.kind),
                            Err(error) if defer_io && error.kind == ErrorKind::Io => {
                                return Ok(ResolvedPath {
                                    path: join_remaining(&actual, parts),
                                    kind: None,
                                    folded,
                                });
                            }
                            Err(error) => return Err(error),
                        }
                    } else {
                        Some(kind)
                    };
                    (actual, kind)
                }
                None => (requested.clone(), None),
            };
            if parts.peek().is_none() {
                return Ok(ResolvedPath {
                    path: next,
                    kind,
                    folded,
                });
            }
            if kind != Some(EntryKind::Dir) {
                // If a doomed non-directory sits at this ancestor, the delete
                // pass removes it before the write pass creates the directory
                // under the checkpoint's requested spelling.
                let prefix = if doomed
                    .is_some_and(|doomed| kind.is_some() && doomed.contains(next.as_str()))
                {
                    requested
                } else {
                    next
                };
                // The observation walk still has to see an ancestor that
                // blocks a selection (for example a FIFO or junction).
                return Ok(ResolvedPath {
                    path: join_remaining(&prefix, parts),
                    kind: None,
                    folded,
                });
            }
            parent = next;
        }
        unreachable!("split always yields at least one component")
    }

    fn resolve_undo_path(
        &mut self,
        rel: &str,
        exact_leaf: bool,
        is_rescued: &impl Fn(&str) -> bool,
    ) -> Result<Option<String>, CheckpointError> {
        let root = self.authority.rooted();
        let (parent_spec, leaf) = match rel.rsplit_once('/') {
            Some((dir, leaf)) => (Some(dir), leaf),
            None => (None, rel),
        };
        let mut parent = String::new();
        if let Some(dir_spec) = parent_spec {
            for part in dir_spec.split('/') {
                let names_fold = self.authority.dir_folds(&parent);
                let requested = join_rel(&parent, part);
                let found = if names_fold {
                    if !self.listings.contains_key(&parent) {
                        let listing = load_listing(root, &parent)?;
                        self.listings.insert(parent.clone(), listing);
                    }
                    match self.listings.get_mut(&parent).and_then(Option::as_mut) {
                        Some(listing) => listing.lookup(root, &parent, part)?,
                        None => None,
                    }
                } else {
                    metadata(root, &requested)?.map(|meta| (part.to_string(), meta.kind))
                };
                let Some((name, kind)) = found else {
                    return Ok(None);
                };
                let actual = join_rel(&parent, &name);
                let kind = if kind == EntryKind::Unknown {
                    metadata(root, &actual)?.map(|meta| meta.kind)
                } else {
                    Some(kind)
                };
                if kind != Some(EntryKind::Dir) {
                    return Ok(None);
                }
                parent = actual;
            }
        }
        let candidate = join_rel(&parent, leaf);
        if !self.authority.dir_folds(&parent) {
            return Ok(Some(candidate));
        }
        if !self.listings.contains_key(&parent) {
            let listing = load_listing(root, &parent)?;
            self.listings.insert(parent.clone(), listing);
        }
        let Some(listing) = self.listings.get_mut(&parent).and_then(Option::as_mut) else {
            return Ok(None);
        };
        if listing.exact.contains_key(leaf) {
            return Ok(Some(candidate));
        }
        if exact_leaf {
            return Ok(None);
        }
        if metadata(root, &candidate)?.is_none() {
            return Ok(None);
        }
        if let Ok(Some((other, _))) = listing.lookup(root, &parent, leaf) {
            if is_rescued(&join_rel(&parent, &other)) {
                return Ok(None);
            }
        }
        Err(unproven_name(&candidate))
    }
}

struct DirListing {
    exact: HashMap<String, EntryKind>,
    folded: Option<HashMap<String, Vec<String>>>,
}

impl DirListing {
    fn from_raw(raw: Vec<DirEntryInfo>) -> Self {
        let mut exact = HashMap::with_capacity(raw.len());
        for item in raw {
            if let Ok(name) = item.name.into_string() {
                exact.insert(name, item.kind);
            }
        }
        Self {
            exact,
            folded: None,
        }
    }

    fn lookup(
        &mut self,
        root: &PlatformRootedDir,
        parent: &str,
        name: &str,
    ) -> Result<Option<(String, EntryKind)>, CheckpointError> {
        if let Some(&kind) = self.exact.get(name) {
            return Ok(Some((name.to_string(), kind)));
        }
        let path = join_rel(parent, name);
        let Some(meta) = metadata(root, &path)? else {
            return Ok(None);
        };
        #[cfg(windows)]
        if meta.kind == EntryKind::Symlink {
            return Err(checkpoint_fs::error::link_unsupported(&path));
        }
        let folded = self.folded.get_or_insert_with(|| {
            let mut folded: HashMap<String, Vec<String>> = HashMap::new();
            for name in self.exact.keys() {
                folded
                    .entry(fold_for_ntfs(name))
                    .or_default()
                    .push(name.clone());
            }
            folded
        });
        let candidates = folded.get(&fold_for_ntfs(name));
        let Some(witness) = identity(root, &path, meta)? else {
            return Err(unproven_name(&path));
        };
        let mut matched = None;
        for candidate in candidates.into_iter().flatten() {
            let rel = join_rel(parent, candidate);
            let Ok(Some(observed)) = metadata(root, &rel) else {
                continue;
            };
            if identity(root, &rel, observed).ok().flatten() == Some(witness) {
                if matched.is_some() {
                    return Err(unproven_name(&path));
                }
                matched = Some((candidate.clone(), observed.kind));
            }
        }
        // A kernel may open names outside the coarse fold (for example
        // ext4 Unicode full-fold). With no witnessed spelling, proceeding
        // could write an unrescued entry. Refuse before displacement.
        matched.map(Some).ok_or_else(|| unproven_name(&path))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Identity {
    Stat(u64, u64),
    #[cfg(windows)]
    Windows(checkpoint_fs::FileId),
}

fn identity(
    root: &PlatformRootedDir,
    path: &str,
    meta: EntryMeta,
) -> Result<Option<Identity>, CheckpointError> {
    if let Some((device, inode)) = meta
        .facts
        .and_then(|facts| Some((facts.device?, facts.inode?)))
    {
        return Ok(Some(Identity::Stat(device, inode)));
    }
    #[cfg(windows)]
    {
        use checkpoint_fs::backend::DirHandle;
        let id = match meta.kind {
            EntryKind::File => root
                .open_regular_file(path)?
                .and_then(|file| checkpoint_fs::file_id(&file).ok()),
            EntryKind::Dir => {
                let mut dir = root.walk_root()?;
                let mut prefix = String::new();
                for part in path.split('/') {
                    prefix = join_rel(&prefix, part);
                    let Some(child) = root.walk_open_dir(&dir, part, &prefix)? else {
                        return Ok(None);
                    };
                    dir = child;
                }
                dir.file_id().ok()
            }
            _ => None,
        };
        Ok(id.map(Identity::Windows))
    }
    #[cfg(not(windows))]
    {
        let _ = (root, path);
        Ok(None)
    }
}

fn load_listing(
    root: &PlatformRootedDir,
    parent: &str,
) -> Result<Option<DirListing>, CheckpointError> {
    let listing = if parent.is_empty() {
        Some(root.walk_list(&root.walk_root()?, ".", LIST_BUDGET)?)
    } else {
        match root.read_dir_bounded(parent, LIST_BUDGET) {
            Ok(listing) => listing,
            Err(error) if error.code == "fs/type-mismatch" => None,
            Err(error) => return Err(error),
        }
    };
    Ok(listing.map(DirListing::from_raw))
}

fn metadata(root: &PlatformRootedDir, path: &str) -> Result<Option<EntryMeta>, CheckpointError> {
    match root.metadata(path) {
        Err(error) if error.code == "fs/type-mismatch" => Ok(None),
        result => result,
    }
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn join_remaining<'a>(prefix: &str, rest: impl Iterator<Item = &'a str>) -> String {
    let mut out = prefix.to_string();
    for part in rest {
        out.push('/');
        out.push_str(part);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ApfsIdentity {
    device: u64,
    inode: u64,
    birth: Option<i128>,
    kind: EntryKind,
}

fn apfs_identity(
    root: &PlatformRootedDir,
    path: &str,
) -> Result<Option<ApfsIdentity>, CheckpointError> {
    let Some(meta) = root.metadata(path)? else {
        return Ok(None);
    };
    let facts = meta.facts.ok_or_else(|| crate::apfs::unproven(path))?;
    Ok(Some(ApfsIdentity {
        device: facts.device.ok_or_else(|| crate::apfs::unproven(path))?,
        inode: facts.inode.ok_or_else(|| crate::apfs::unproven(path))?,
        birth: facts.birth_ns,
        kind: meta.kind,
    }))
}

fn apfs_list(
    root: &PlatformRootedDir,
    parent: &str,
    policy: ApfsNamePolicy,
) -> Result<(crate::apfs::Names, HashSet<String>), CheckpointError> {
    let listing = if parent.is_empty() {
        root.walk_list(&root.walk_root()?, ".", LIST_BUDGET)?
    } else {
        root.read_dir_bounded(parent, LIST_BUDGET)?
            .ok_or_else(|| crate::apfs::unproven(parent))?
    };
    let mut names = crate::apfs::Names::default();
    let mut exact = HashSet::with_capacity(listing.len());
    for item in listing {
        if let Some(name) = item.name.to_str() {
            names.insert(policy, name);
            exact.insert(name.to_string());
        }
    }
    Ok((names, exact))
}

fn apfs_resolve_undo_paths(
    authority: &LiveTreeAuthority,
    policy: ApfsNamePolicy,
    paths: &[String],
    exact_leaf: bool,
    is_rescued: &impl Fn(&str) -> bool,
) -> Result<Vec<String>, CheckpointError> {
    let root = authority.rooted();
    let mut directories: HashMap<String, (crate::apfs::Names, HashSet<String>)> = HashMap::new();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in paths {
        crate::apfs::validate_path(policy, path)?;
        let mut parent = String::new();
        let mut parts = path.split('/').peekable();
        let mut found = None;
        while let Some(name) = parts.next() {
            if !directories.contains_key(&parent) {
                let dir = apfs_list(root, &parent, policy)?;
                directories.insert(parent.clone(), dir);
            }
            let requested = join_rel(&parent, name);
            if parts.peek().is_none() {
                let (names, exact) = &directories[&parent];
                if exact.contains(name) {
                    if apfs_identity(root, &requested)?.is_none() {
                        return Err(crate::apfs::unproven(&requested));
                    }
                    found = Some(requested);
                } else if !exact_leaf {
                    let native = apfs_identity(root, &requested)?;
                    let listed = names
                        .find(policy, name)
                        .map_err(|()| crate::apfs::unproven(&requested))?;
                    match (listed, native) {
                        (None, None) => {}
                        (Some(listed_name), Some(witness)) => {
                            let listed_path = join_rel(&parent, listed_name);
                            if apfs_identity(root, &listed_path)? != Some(witness)
                                || !is_rescued(&listed_path)
                            {
                                return Err(crate::apfs::unproven(&requested));
                            }
                        }
                        (None, Some(_)) | (Some(_), None) => {
                            return Err(crate::apfs::unproven(&requested));
                        }
                    }
                }
                break;
            }
            let native = apfs_identity(root, &requested)?;
            let listed = directories[&parent]
                .0
                .find(policy, name)
                .map_err(|()| crate::apfs::unproven(&requested))?;
            match (listed, native) {
                (None, None) => break,
                (None, Some(_)) | (Some(_), None) => {
                    return Err(crate::apfs::unproven(&requested));
                }
                (Some(listed_name), Some(witness)) => {
                    let listed_path = join_rel(&parent, listed_name);
                    if requested != listed_path
                        && apfs_identity(root, &listed_path)? != Some(witness)
                    {
                        return Err(crate::apfs::unproven(&requested));
                    }
                    if witness.kind != EntryKind::Dir {
                        break;
                    }
                    parent = listed_path;
                }
            }
        }
        if let Some(resolved) = found {
            if seen.insert(resolved.clone()) {
                out.push(resolved);
            }
        }
    }
    Ok(out)
}

fn unproven_name(path: &str) -> CheckpointError {
    refusal(
        "restore/rescue-name-unproven",
        format!(
            "the filesystem resolves {path:?}, but its on-disk spelling cannot be proved. \
             Use the exact spelling or move the entry aside before retrying. Nothing was changed"
        ),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("reason", JsonValue::from("case-mismatch")),
        ]),
    )
}

impl LiveTreeAuthority {
    /// Resolve only the selected paths. An absent suffix keeps its proposed
    /// spelling, and a blocking ancestor stays visible to the scoped walk.
    pub fn resolve_restore_scope(
        &self,
        selectors: &[String],
    ) -> Result<Vec<String>, CheckpointError> {
        if self.apfs_names().is_some() || selectors.iter().any(String::is_empty) {
            return Ok(selectors.to_vec());
        }
        let mut names = NameResolver::new(self);
        selectors
            .iter()
            .map(|selector| {
                let semantics = self.name_semantics();
                if semantics.refuses_aliases() && checkpoint_fs::ntfs::path_may_be_alias(selector)
                    || semantics.ntfs_names
                        && checkpoint_fs::ntfs::unwritable_path_reason(selector).is_some()
                {
                    // Leave name admission to the planner. Probing a Windows
                    // short name or a device spelling could open something else.
                    return Ok(selector.clone());
                }
                names
                    .resolve_for_scope(selector)
                    .map(|resolved| resolved.path)
            })
            .collect()
    }

    /// Resolve recorded undo paths through the live tree's per-directory name
    /// resolution for a new intent whose `planned_writes` hold exact written
    /// leaf spellings (only parent directory components fold).
    pub fn resolve_undo_paths(&self, paths: &[String]) -> Result<Vec<String>, CheckpointError> {
        self.resolve_undo_paths_for(paths, true, |_| false)
    }

    /// Resolve recorded undo paths through the live tree's per-directory name
    /// resolution. Only parent directory components fold; the leaf must match
    /// exactly. When only a folded variant of the leaf exists:
    /// - if `exact_leaf` (new intent), leave the case variant alone;
    /// - if `!exact_leaf` (older intent), refuse rather than guess unless
    ///   `is_rescued` reports the rescue already holds that on-disk path.
    pub fn resolve_undo_paths_for(
        &self,
        paths: &[String],
        exact_leaf: bool,
        is_rescued: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>, CheckpointError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(policy) = self.apfs_names() {
            return apfs_resolve_undo_paths(self, policy, paths, exact_leaf, &is_rescued);
        }
        let mut names = NameResolver::new(self);
        let semantics = self.name_semantics();
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            if checkpoint_fs::validate_rel_path(path).is_err()
                || (semantics.refuses_aliases() && checkpoint_fs::ntfs::path_may_be_alias(path))
                || (semantics.ntfs_names
                    && checkpoint_fs::ntfs::unwritable_path_reason(path).is_some())
            {
                return Err(unproven_name(path));
            }
            if let Some(resolved) = names.resolve_undo_path(path, exact_leaf, &is_rescued)? {
                if seen.insert(resolved.clone()) {
                    out.push(resolved);
                }
            }
        }
        Ok(out)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use checkpoint_fs::NameSemantics;

    /// A whole volume proven to fold case (the resolver's folding branch).
    const FOLDING: NameSemantics = NameSemantics {
        case_insensitive: true,
        ntfs_names: false,
        uncertain: false,
        may_fold_case: false,
    };

    fn with_tree(test: &str, run: impl FnOnce(&std::path::Path, LiveTreeAuthority)) {
        let root =
            std::env::temp_dir().join(format!("ckpt-resolve-names-{test}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let held = PlatformRootedDir::open(&root).unwrap();
        run(&root, LiveTreeAuthority::from_rooted(held, &root).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn listing(names: &[&str]) -> DirListing {
        DirListing::from_raw(
            names
                .iter()
                .map(|name| DirEntryInfo {
                    name: (*name).into(),
                    kind: EntryKind::File,
                })
                .collect(),
        )
    }

    #[test]
    fn coarse_fold_siblings_use_the_entry_identity_even_on_an_uncertain_volume() {
        with_tree("greek", |root, mut authority| {
            authority.names = NameSemantics {
                uncertain: true,
                ..NameSemantics::default()
            };
            std::fs::write(root.join("Β"), b"original").unwrap();
            std::fs::write(root.join("ϐ"), b"distinct neighbour").unwrap();
            // Linux hard links simulate the name lookup an NTFS client sees:
            // the requested spelling opens the listed capital beta, while
            // another listed name shares the conservative comparison key.
            std::fs::hard_link(root.join("Β"), root.join("β")).unwrap();
            assert_eq!(fold_for_ntfs("Β"), fold_for_ntfs("ϐ"));
            let mut resolver = NameResolver::new(&authority);
            resolver
                .listings
                .insert(String::new(), Some(listing(&["Β", "ϐ"])));
            let chosen = resolver.resolve("β").unwrap();
            assert_eq!(chosen.path, "Β");
            assert_eq!(chosen.kind, Some(EntryKind::File));
            assert!(chosen.folded);
            assert_eq!(
                std::fs::read(root.join("ϐ")).unwrap(),
                b"distinct neighbour"
            );
        });
    }

    #[test]
    fn a_full_fold_alias_on_a_folding_volume_refuses_before_capture() {
        with_tree("full-fold", |root, mut authority| {
            authority.names = FOLDING;
            std::fs::create_dir(root.join("Selected")).unwrap();
            std::fs::write(root.join("Selected/Straße"), b"original").unwrap();
            std::fs::hard_link(root.join("Selected/Straße"), root.join("Selected/STRASSE"))
                .unwrap();
            assert_ne!(fold_for_ntfs("Straße"), fold_for_ntfs("STRASSE"));
            let mut resolver = NameResolver::new(&authority);
            resolver
                .listings
                .insert("Selected".into(), Some(listing(&["Straße"])));
            let error = resolver.resolve("Selected/STRASSE").err().unwrap();
            assert_eq!(error.code, "restore/rescue-name-unproven");
            assert_eq!(
                std::fs::read(root.join("Selected/Straße")).unwrap(),
                b"original"
            );
        });
    }

    #[test]
    fn both_observation_walks_keep_the_same_error_contract() {
        use checkpoint_capture::{ignore::IgnoreSet, walk::Boundary};
        use std::os::unix::ffi::OsStringExt;

        with_tree("observe-error", |root, authority| {
            let invalid = std::ffi::OsString::from_vec(b"invalid-\xff".to_vec());
            std::fs::write(root.join(invalid), b"bytes").unwrap();
            let boundary = Boundary::new(root);
            let ignore = IgnoreSet::none();
            let whole = authority.walk_observed(&boundary, &ignore).unwrap_err();
            let scoped = authority
                .walk_observed_matching(&boundary, &ignore, &|_| true)
                .unwrap_err();
            assert_eq!(whole.code, "verbs/observe-failed");
            assert_eq!(scoped.code, whole.code);
            assert_eq!(scoped.message, whole.message);
        });
    }

    #[test]
    fn resolve_undo_paths_matches_folded_spellings_and_refuses_ambiguity_or_aliases() {
        with_tree("undo-paths", |root, mut authority| {
            authority.names = FOLDING;
            std::fs::create_dir_all(root.join("box/dir")).unwrap();
            std::fs::write(root.join("box/dir/new.txt"), b"created").unwrap();
            std::fs::hard_link(root.join("box/dir/new.txt"), root.join("box/dir/New.txt")).unwrap();

            // `resolve_for_write` resolves parent components through the
            // folding listing while keeping the checkpoint's exact leaf name
            // (`durable_write_replacing` displaces the old leaf aside).
            let mut resolver = NameResolver::new(&authority);
            resolver
                .listings
                .insert("box/dir".into(), Some(listing(&["new.txt"])));
            let resolved = resolver
                .resolve_for_write("box/dir/New.txt", &HashSet::new())
                .unwrap();
            assert_eq!(resolved.path, "box/dir/New.txt");

            // Undo path resolution never folds the leaf: when only `NEW.txt`
            // is listed in a folding directory, a new intent leaves it alone
            // while an older intent refuses rather than guessing.
            resolver
                .listings
                .insert("box/dir".into(), Some(listing(&["new.txt"])));
            assert_eq!(
                resolver
                    .resolve_undo_path("box/dir/New.txt", true, &|_| false)
                    .unwrap(),
                None,
                "new intent must leave case-variant leaf alone"
            );
            let legacy_err = resolver
                .resolve_undo_path("box/dir/New.txt", false, &|_| false)
                .unwrap_err();
            assert_eq!(legacy_err.code, "restore/rescue-name-unproven");
            // When the rescue already holds the on-disk variant, older intents
            // do not spuriously refuse.
            assert_eq!(
                resolver
                    .resolve_undo_path("box/dir/New.txt", false, &|p| p == "box/dir/new.txt")
                    .unwrap(),
                None
            );
            // Exact leaf matches cleanly for both new and older intents.
            assert_eq!(
                resolver
                    .resolve_undo_path("box/dir/new.txt", true, &|_| false)
                    .unwrap(),
                Some("box/dir/new.txt".to_string())
            );

            // A doomed regular file at the ancestor lets `resolve_for_write`
            // keep the checkpoint's spelling for the replacement directory.
            std::fs::write(root.join("box/dir/leaf"), b"old file").unwrap();
            std::fs::hard_link(root.join("box/dir/leaf"), root.join("box/dir/Leaf")).unwrap();
            resolver
                .listings
                .insert("box/dir".into(), Some(listing(&["leaf"])));
            let doomed = HashSet::from(["box/dir/leaf"]);
            let after_delete = resolver
                .resolve_for_write("box/dir/Leaf/child.txt", &doomed)
                .unwrap();
            assert_eq!(after_delete.path, "box/dir/Leaf/child.txt");
        });

        with_tree("undo-paths-live-refusals", |root, mut authority| {
            std::fs::create_dir_all(root.join("box")).unwrap();
            std::fs::write(root.join("box/new.txt"), b"created").unwrap();
            std::fs::hard_link(root.join("box/new.txt"), root.join("box/New.txt")).unwrap();
            std::fs::hard_link(root.join("box/new.txt"), root.join("box/NEW.txt")).unwrap();
            authority.names = FOLDING;
            // Live listing has `new.txt`, `New.txt`, `NEW.txt`, while `nEw.txt`
            // resolves to the same inode via a fourth hardlink only in a real
            // folding FS; simulate a 2-candidate listing via `NameResolver`.
            let mut resolver = NameResolver::new(&authority);
            resolver
                .listings
                .insert("box".into(), Some(listing(&["new.txt", "New.txt"])));
            let ambiguous = resolver.resolve("box/NEW.txt").err().unwrap();
            assert_eq!(ambiguous.code, "restore/rescue-name-unproven");

            // On a case-sensitive volume, `Dir/new.txt` never folds to `dir/new.txt`
            // (and absent `Dir` yields no undo target).
            authority.names = NameSemantics::default();
            std::fs::create_dir(root.join("dir")).unwrap();
            std::fs::write(root.join("dir/new.txt"), b"untouched").unwrap();
            let cs = authority
                .resolve_undo_paths(&["Dir/new.txt".into()])
                .unwrap();
            assert!(cs.is_empty(), "{cs:?}");
            let exact = authority
                .resolve_undo_paths(&["dir/new.txt".into()])
                .unwrap();
            assert_eq!(exact, vec!["dir/new.txt".to_string()]);

            // Invalid paths and Windows short-name aliases refuse cleanly.
            let bad = authority
                .resolve_undo_paths(&["../escape".into()])
                .unwrap_err();
            assert_eq!(bad.code, "restore/rescue-name-unproven");
            authority.names = NameSemantics {
                case_insensitive: true,
                ntfs_names: true,
                ..NameSemantics::default()
            };
            let alias = authority
                .resolve_undo_paths(&["PROGRA~1/new.txt".into()])
                .unwrap_err();
            assert_eq!(alias.code, "restore/rescue-name-unproven");
        });
    }
}
