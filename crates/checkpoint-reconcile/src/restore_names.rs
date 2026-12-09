//! Resolve the on-disk spelling selected by a non-APFS restore.

use std::collections::HashMap;

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};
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

    pub fn resolve(&mut self, rel: &str) -> Result<ResolvedPath, CheckpointError> {
        let root = self.authority.rooted();
        let mut parent = String::new();
        let mut folded = false;
        let mut parts = rel.split('/').peekable();
        while let Some(part) = parts.next() {
            let names_fold = self.authority.dir_folds(&parent);
            folded |= names_fold;
            let requested = join_rel(&parent, part);
            if !folded && parts.peek().is_none() {
                // An exact POSIX leaf needs no rescue spelling probe. The
                // observation walk will classify it if it is selected.
                return Ok(ResolvedPath {
                    path: requested,
                    kind: None,
                    folded,
                });
            }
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
            let (next, kind) = match found {
                Some((name, kind)) => {
                    let actual = join_rel(&parent, &name);
                    let kind = if kind == EntryKind::Unknown {
                        metadata(root, &actual)?.map(|meta| meta.kind)
                    } else {
                        Some(kind)
                    };
                    (actual, kind)
                }
                None => (requested, None),
            };
            if parts.peek().is_none() {
                return Ok(ResolvedPath {
                    path: next,
                    kind,
                    folded,
                });
            }
            if kind != Some(EntryKind::Dir) {
                // The observation walk still has to see an ancestor that
                // blocks a selection (for example a FIFO or junction).
                return Ok(ResolvedPath {
                    path: format!("{next}/{}", parts.collect::<Vec<_>>().join("/")),
                    kind: None,
                    folded,
                });
            }
            parent = next;
        }
        unreachable!("split always yields at least one component")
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
                names.resolve(selector).map(|resolved| resolved.path)
            })
            .collect()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use checkpoint_fs::NameSemantics;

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
    fn a_full_fold_alias_below_a_posix_root_refuses_before_capture() {
        with_tree("full-fold", |root, mut authority| {
            authority.names = NameSemantics::default();
            std::fs::create_dir(root.join("Selected")).unwrap();
            std::fs::write(root.join("Selected/Straße"), b"original").unwrap();
            std::fs::hard_link(root.join("Selected/Straße"), root.join("Selected/STRASSE"))
                .unwrap();
            assert_ne!(fold_for_ntfs("Straße"), fold_for_ntfs("STRASSE"));
            authority
                .dir_folds
                .lock()
                .unwrap()
                .insert("Selected".into(), true);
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
}
