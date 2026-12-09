//! Finding the store, and the project directory it belongs to, the way git
//! finds `.git`: walk up from the working directory to the nearest directory
//! that holds a `.checkpoints`.
//!
//! A wrong answer here means saving or restoring the wrong directory, so the
//! walk is deliberately timid (docs/HAZARDS.md H60-H64):
//!
//! * the nearest store wins, so a project nested inside another saves into its
//!   own store and never into the outer one;
//! * it never climbs out of a filesystem: a directory that is a mount point,
//!   or sits on a different device than its parent, is the top;
//! * it never looks above the directory that contains `$HOME`'s parent, so a
//!   stray `/home/.checkpoints` cannot capture every user's work;
//! * a nearest `.checkpoints` that is not a usable store ends the search with
//!   a refusal; it is never skipped in favour of an outer one;
//! * the walk follows the real path of the working directory, so a symlinked
//!   cwd finds the store of the directory it really is.

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::layout::WORKSPACE_MARKER;
use checkpoint_format::{JsonObject, JsonValue};

use crate::store::{CliError, DEFAULT_STORE_DIR};

/// Why a climb stopped without finding a store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// Reached `/` (or a drive root).
    TopOfFilesystem,
    /// The next directory up is the parent of `$HOME`.
    AboveHome(PathBuf),
    /// This directory is a mount point, or is on another device than its
    /// parent.
    MountBoundary(PathBuf),
    /// The mount table could not be read, so the walk would not guess.
    MountTableUnreadable(PathBuf, String),
}

impl Stopped {
    fn describe(&self) -> String {
        match self {
            Stopped::TopOfFilesystem => "the top of the filesystem".to_string(),
            Stopped::AboveHome(home_parent) => format!(
                "your home directory (it does not look in {})",
                home_parent.display()
            ),
            Stopped::MountBoundary(dir) => format!(
                "{}, which is the top of its filesystem (it does not cross into another one)",
                dir.display()
            ),
            Stopped::MountTableUnreadable(dir, why) => format!(
                "{} (the mount table could not be read: {why})",
                dir.display()
            ),
        }
    }
}

/// A `.checkpoints` found by the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    /// The directory holding the store: the project root.
    pub holder: PathBuf,
    pub store: PathBuf,
    /// The nearest directory on the way up, the start included, that carries
    /// a `.checkpoint-workspace` marker: the start is inside a workspace tree.
    pub workspace_tree: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Search {
    Found(Found),
    NotFound {
        start: PathBuf,
        stopped: Stopped,
        /// As [`Found::workspace_tree`]: the nearest workspace marker the
        /// walk passed before it stopped.
        workspace_tree: Option<PathBuf>,
    },
}

/// The file the account database is read from: the real one, unless the
/// `test-seams` hook (`CHECKPOINT_ALLOW_TEST_HOOKS=1` +
/// `CHECKPOINT_RS_PASSWD_FILE`) is compiled in and enabled.
fn passwd_path() -> PathBuf {
    checkpoint_format::seam::test_passwd_file().unwrap_or_else(|| PathBuf::from("/etc/passwd"))
}

/// A home directory and where its spelling came from. `canonical` is false
/// only for a Windows home that exists but whose final path could not be
/// read: it is kept by its own spelling and is always compared by the folded
/// fallback, whatever its prefix says (docs/HAZARDS.md H182).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Home {
    pub(crate) path: PathBuf,
    #[cfg_attr(not(windows), allow(dead_code))]
    canonical: bool,
}

impl Home {
    pub(crate) fn canonical(path: PathBuf) -> Self {
        Self {
            path,
            canonical: true,
        }
    }

    #[cfg(windows)]
    fn fallback(path: PathBuf) -> Self {
        Self {
            path,
            canonical: false,
        }
    }
}

/// The home directories this process could be said to have, resolved to real
/// existing directories: `$HOME`, the account database's entry for the
/// effective user, and on Windows the profile directory. All of them count as
/// home, so a wrong or missing `$HOME` (cron, systemd, CI, `sudo`) does not
/// turn the real home directory into an ordinary project. Empty means home
/// could not be told at all.
pub(crate) fn home_dirs() -> Vec<Home> {
    let mut raw: Vec<PathBuf> = Vec::new();
    for var in ["HOME", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(var).filter(|value| !value.is_empty()) {
            raw.push(PathBuf::from(value));
        }
    }
    if let (Some(drive), Some(path)) = (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
    {
        let mut joined = drive;
        joined.push(path);
        raw.push(PathBuf::from(joined));
    }
    if let Some(uid) = checkpoint_fs::account::effective_uid() {
        if let Ok(text) = std::fs::read_to_string(passwd_path()) {
            raw.extend(checkpoint_fs::account::home_in_passwd(&text, uid));
        }
        #[cfg(target_os = "macos")]
        raw.extend(checkpoint_fs::account::home_from_directory_service(uid));
    }
    resolve_homes(raw)
}

fn resolve_homes(raw: Vec<PathBuf>) -> Vec<Home> {
    let mut homes: Vec<Home> = Vec::new();
    for candidate in raw.into_iter().filter(|path| path.is_absolute()) {
        match std::fs::canonicalize(&candidate) {
            Ok(real) => {
                if real.is_dir() && !homes.iter().any(|home| home.path == real) {
                    homes.push(Home::canonical(real));
                }
            }
            // A Windows home that exists but whose final path cannot be read
            // (an SMB share that refuses the normalization query) still bounds
            // discovery: keep its own absolute spelling, marked as not
            // canonical so `windows_path_matches` compares it by the folded
            // fallback (H182).
            #[cfg(windows)]
            Err(_) => {
                if let Some(kept) = windows_fallback_home(&candidate) {
                    if !homes.iter().any(|home| home.path == kept) {
                        homes.push(Home::fallback(kept));
                    }
                }
            }
            #[cfg(not(windows))]
            Err(_) => {}
        }
    }
    homes
}

/// The spelling a Windows home keeps when it exists but cannot be
/// canonicalized. A verbatim spelling (`\\?\C:\...`, `\\?\UNC\...`,
/// `\\?\Volume{GUID}\...`) is kept exactly as given: Windows opens it without
/// normalizing it, so stripping its prefix could name a different directory
/// (`\\?\...\alice.` is a directory `alice.`, but `...\alice.` opens `alice`).
/// The reversible drive and UNC prefixes are only set aside while comparing,
/// in `windows_plain_key`. A plain spelling is normalized with Windows' own
/// lexical rules (`..`, `.`, separators, trailing dots), as Windows opens it,
/// so its parent is the directory the walk will reach. Nothing is ever
/// resolved against the working directory: a spelling that is not fully
/// qualified (relative, drive-relative `C:x`, root-relative `\x`) is not kept.
#[cfg(windows)]
fn windows_fallback_home(candidate: &Path) -> Option<PathBuf> {
    if !candidate.is_absolute() || !candidate.is_dir() {
        return None;
    }
    if candidate.to_str()?.starts_with(r"\\?\") {
        return Some(candidate.to_path_buf());
    }
    std::path::absolute(candidate).ok()
}

/// The identity of a directory. Used for Unix bind mount aliases and by
/// the Windows fixture that verifies two spellings open different directories.
#[cfg(any(not(windows), test))]
fn identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        checkpoint_fs::PlatformRootedDir::open(path)
            .ok()
            .map(|dir| (dir.identity().device, dir.identity().inode))
    }
}

#[cfg(not(windows))]
fn same_directory(a: &Path, b: &Path) -> bool {
    a == b
        || match (identity(a), identity(b)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
}

/// Drop a verbatim prefix only where the plain spelling names the same
/// directory: `\\?\C:\...` becomes `C:\...` and `\\?\UNC\server\...` becomes
/// `\\server\...`. Any other verbatim spelling (`\\?\Volume{...}\`) is
/// returned unchanged, since removing its prefix would leave a relative path.
#[cfg(any(windows, test))]
fn strip_windows_verbatim(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 4 && bytes[..3].eq_ignore_ascii_case(b"UNC") && bytes[3] == b'\\' {
            return std::borrow::Cow::Owned(format!(r"\\{}", &rest[4..]));
        }
        // `\\?\C:` alone names the volume device, not its root directory.
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            return std::borrow::Cow::Borrowed(rest);
        }
    }
    std::borrow::Cow::Borrowed(path)
}

#[cfg(any(windows, test))]
fn windows_plain_key(path: &str) -> String {
    let stripped = strip_windows_verbatim(path);
    let normalized = stripped.replace('/', "\\");
    let trimmed = normalized.trim_end_matches('\\');
    let key = if trimmed.len() == 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
    {
        format!("{trimmed}\\")
    } else {
        trimmed.to_string()
    };
    checkpoint_fs::ntfs::fold_for_ntfs(&key)
}

/// Compare a walked Windows directory against a home or home-parent path
/// without relying on `(volume_serial, file_index)` (which can collide across
/// SMB shares; docs/HAZARDS.md H182). `target_canonical` says whether the
/// target came from `canonicalize` (it is never inferred from its prefix).
/// When both sides are canonical, compare them exactly; otherwise compare
/// them case-insensitively with any reversible drive or UNC `\\?\` prefix
/// stripped.
#[cfg(any(windows, test))]
fn windows_path_matches(
    candidate: &Path,
    candidate_canon: Option<&Path>,
    target: &Path,
    target_canonical: bool,
) -> bool {
    // Both sides canonical: compare exactly. Canonical names carry the
    // directory's real spelling, and a case-sensitive NTFS directory can hold
    // two names that differ only by case, so folding here could stop the walk
    // at a sibling of the home parent.
    if let (Some(canon), true) = (candidate_canon, target_canonical) {
        return canon == target;
    }
    let folded_equal = |spelling: &Path| {
        spelling == target
            || match (spelling.to_str(), target.to_str()) {
                (Some(a), Some(b)) => windows_plain_key(a) == windows_plain_key(b),
                _ => false,
            }
    };
    if !target_canonical {
        // A target kept by its own spelling (a volume GUID path, say) may
        // match the walked spelling where the canonical one names the volume
        // by drive letter: either is enough to stop the walk.
        return candidate_canon.is_some_and(folded_equal) || folded_equal(candidate);
    }
    folded_equal(candidate_canon.unwrap_or(candidate))
}

#[cfg(any(windows, test))]
fn windows_holder_is_home(holder: &Path, canonical: Option<&Path>, homes: &[Home]) -> bool {
    homes
        .iter()
        .any(|home| windows_path_matches(holder, canonical, &home.path, home.canonical))
}

#[cfg(windows)]
fn windows_matches_any(
    candidate: &Path,
    candidate_canon: Option<&Path>,
    targets: &[(&Path, bool)],
) -> bool {
    targets.iter().any(|&(target, canonical)| {
        windows_path_matches(candidate, candidate_canon, target, canonical)
    })
}

#[cfg(unix)]
fn device(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|meta| meta.dev())
}

/// Off unix the volume is read through the filesystem authority: on Windows
/// it is the volume serial number of the directory's handle
/// (`GetFileInformationByHandle`, inside `checkpoint-fs`, which owns the
/// unsafe code). A directory that cannot be opened reads as an error, which
/// the caller takes as "the top".
#[cfg(not(unix))]
fn device(path: &Path) -> std::io::Result<u64> {
    checkpoint_fs::PlatformRootedDir::open(path)
        .map(|dir| dir.identity().device)
        .map_err(|err| std::io::Error::other(err.to_string()))
}

/// Is `dir` the top of its filesystem? A different device than the parent
/// says so on every unix; the mount table adds the same-device bind mount.
fn top_of_filesystem(dir: &Path, parent: &Path) -> Option<Stopped> {
    let differs = match (device(dir), device(parent)) {
        (Ok(a), Ok(b)) => a != b,
        // A directory we cannot even stat is not one to climb out of.
        _ => true,
    };
    if differs {
        return Some(Stopped::MountBoundary(dir.to_path_buf()));
    }
    match checkpoint_fs::mounts::is_mount_point(dir) {
        Ok(true) => Some(Stopped::MountBoundary(dir.to_path_buf())),
        Ok(false) => None,
        Err(why) => Some(Stopped::MountTableUnreadable(
            dir.to_path_buf(),
            why.to_string(),
        )),
    }
}

/// Walk up from `start` (an absolute directory) looking for a `.checkpoints`.
pub(crate) fn search(start: &Path, homes: &[Home]) -> Result<Search, CliError> {
    #[cfg(not(windows))]
    let home_parents: Vec<&Path> = homes.iter().filter_map(|home| home.path.parent()).collect();
    // On Windows each boundary carries whether its spelling is canonical.
    #[cfg(windows)]
    let home_parents: Vec<(&Path, bool)> = homes
        .iter()
        .filter_map(|home| home.path.parent().map(|parent| (parent, home.canonical)))
        .collect();
    #[cfg(windows)]
    let homes_with_parent: Vec<(&Path, bool)> = homes
        .iter()
        .filter(|home| home.path.parent().is_some())
        .map(|home| (home.path.as_path(), home.canonical))
        .collect();
    let mut dir = start.to_path_buf();
    // On Windows, lazily cache `canonicalize(&dir)` so each walked directory is
    // canonicalized at most once and nothing is probed when `.checkpoints` sits
    // in `start` itself (docs/HAZARDS.md H182).
    #[cfg(windows)]
    let mut dir_canon: Option<Option<PathBuf>> = None;
    let mut workspace_tree: Option<PathBuf> = None;
    loop {
        if workspace_tree.is_none() && std::fs::symlink_metadata(dir.join(WORKSPACE_MARKER)).is_ok()
        {
            workspace_tree = Some(dir.clone());
        }
        let candidate = dir.join(DEFAULT_STORE_DIR);
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => {
                return Ok(Search::Found(Found {
                    holder: dir,
                    store: candidate,
                    workspace_tree,
                }))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(refusal(
                    "cli/no-project",
                    format!("cannot look for a store in {}: {err}", dir.display()),
                    JsonObject::from([("searched", JsonValue::from(dir.display().to_string()))]),
                )
                .into())
            }
        }
        let Some(parent) = dir.parent().map(Path::to_path_buf) else {
            return Ok(Search::NotFound {
                start: start.to_path_buf(),
                stopped: Stopped::TopOfFilesystem,
                workspace_tree,
            });
        };
        #[cfg(not(windows))]
        if home_parents.contains(&parent.as_path()) {
            return Ok(Search::NotFound {
                start: start.to_path_buf(),
                stopped: Stopped::AboveHome(parent),
                workspace_tree,
            });
        }
        #[cfg(windows)]
        let parent_canon = if home_parents.is_empty() && homes_with_parent.is_empty() {
            None
        } else {
            Some(std::fs::canonicalize(&parent).ok())
        };
        #[cfg(windows)]
        if windows_matches_any(
            &parent,
            parent_canon.as_ref().and_then(Option::as_deref),
            &home_parents,
        ) {
            return Ok(Search::NotFound {
                start: start.to_path_buf(),
                stopped: Stopped::AboveHome(parent),
                workspace_tree,
            });
        }
        if let Some(stopped) = top_of_filesystem(&dir, &parent) {
            return Ok(Search::NotFound {
                start: start.to_path_buf(),
                stopped,
                workspace_tree,
            });
        }
        #[cfg(windows)]
        if !homes_with_parent.is_empty() {
            let cur_canon = dir_canon
                .get_or_insert_with(|| std::fs::canonicalize(&dir).ok())
                .as_deref();
            if windows_matches_any(&dir, cur_canon, &homes_with_parent) {
                return Ok(Search::NotFound {
                    start: start.to_path_buf(),
                    stopped: Stopped::AboveHome(parent),
                    workspace_tree,
                });
            }
        }
        #[cfg(windows)]
        {
            dir_canon = parent_canon;
        }
        dir = parent;
    }
}

/// A store in `$HOME` (or at the root of a filesystem) is a home-directory
/// store, not the store of every directory below it: a new project that has
/// not been `init`ed would otherwise save, undo, delete and collect in it
/// without a word. It is used from the directory it is in, or when stated.
pub(crate) fn home_store_refusal(found: &Found, cwd: &Path, homes: &[Home]) -> Option<CliError> {
    if found.holder == cwd {
        return None;
    }
    #[cfg(windows)]
    let is_home = windows_holder_is_home(
        &found.holder,
        std::fs::canonicalize(&found.holder).ok().as_deref(),
        homes,
    );
    // A Unix bind mount of home is still the same catch-all store.
    #[cfg(not(windows))]
    let is_home = homes
        .iter()
        .any(|home| same_directory(&home.path, &found.holder));
    // The root of the filesystem catches everything below it. The root of
    // some other mounted volume does not: a project on its own volume, or a
    // Docker bind of the working directory, holds an ordinary store, used
    // from below as git uses a .git (the receipt still names it).
    let is_root = found.holder.parent().is_none();
    // With no home known at all, nothing says this store is not home's.
    let unknown = homes.is_empty();
    if !is_home && !is_root && !unknown {
        return None;
    }
    let what = if is_home {
        "in your home directory".to_string()
    } else if is_root {
        "at the root of the filesystem".to_string()
    } else {
        "above you, and ckpt cannot tell where your home directory is (HOME is unset, \
         empty or not a directory, and the account database does not name one), so it cannot \
         tell that this is not your home store"
            .to_string()
    };
    Some(
        refusal(
            "cli/discovered-home",
            format!(
                "the only store above {} is {}, {what} — not a store for this directory. \
                 Nothing was done. cd to {} to use it, run `ckpt init` here to make a store \
                 for this directory, or pass --store <dir> (and --root <dir> for save).",
                cwd.display(),
                found.store.display(),
                found.holder.display()
            ),
            JsonObject::from([
                ("cwd", JsonValue::from(cwd.display().to_string())),
                ("store", JsonValue::from(found.store.display().to_string())),
            ]),
        )
        .into(),
    )
}

/// Where a command's store came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Origin {
    /// `--store`.
    Flag,
    /// Found by walking up from the working directory.
    Found(Found),
    /// Named by the marker of the workspace tree (this directory) that a
    /// `ckpt ws` command was run in.
    Marker(PathBuf),
    /// Nothing found: the old default, `.checkpoints` in the working
    /// directory, which will then fail to open with `cli/no-project`.
    Default,
}

pub(crate) struct StoreLocation {
    pub path: PathBuf,
    pub origin: Origin,
    /// Set when the search ended without finding a store.
    pub not_found: Option<(PathBuf, Stopped)>,
}

/// The refusal for a search that found nothing.
pub(crate) fn not_found_refusal(start: &Path, stopped: &Stopped) -> CliError {
    refusal(
        "cli/no-project",
        format!(
            "no store found in {} or the directories above it (the search stopped at {}) \
             — run `ckpt init --project <id>` in the project directory first, or pass --store <dir>",
            start.display(),
            stopped.describe()
        ),
        JsonObject::from([
            ("searched_from", JsonValue::from(start.display().to_string())),
            ("store", JsonValue::from(start.join(DEFAULT_STORE_DIR).display().to_string())),
        ]),
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn fresh_path(tag: &str) -> PathBuf {
            let path = std::env::temp_dir().join(format!(
                "ckpt-discover-{tag}-{}-{}-{}",
                std::process::id(),
                {
                    // The clock alone is not unique (a coarse Windows timer gives two
                    // parallel tests the same reading); this counter is.
                    static COUNTER: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                },
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir(&path).unwrap();
            path
        }

        fn new(tag: &str) -> Temp {
            Temp(std::fs::canonicalize(Self::fresh_path(tag)).unwrap())
        }

        #[cfg(windows)]
        fn new_plain(tag: &str) -> Temp {
            Temp(Self::fresh_path(tag))
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn found(search: Search) -> Found {
        match search {
            Search::Found(found) => found,
            other => panic!("expected a store, got {other:?}"),
        }
    }

    #[test]
    fn the_nearest_store_wins_so_a_nested_project_never_saves_into_the_outer_one() {
        let t = Temp::new("nested");
        std::fs::create_dir_all(t.0.join(".checkpoints")).unwrap();
        std::fs::create_dir_all(t.0.join("inner/src/deep")).unwrap();
        std::fs::create_dir_all(t.0.join("inner/.checkpoints")).unwrap();
        let from_inner = found(search(&t.0.join("inner/src/deep"), &[]).unwrap());
        assert_eq!(from_inner.holder, t.0.join("inner"));
        let from_outer = found(search(&t.0, &[]).unwrap());
        assert_eq!(from_outer.holder, t.0);
    }

    #[test]
    fn the_walk_finds_the_store_from_a_subdirectory() {
        let t = Temp::new("sub");
        std::fs::create_dir_all(t.0.join(".checkpoints")).unwrap();
        std::fs::create_dir_all(t.0.join("a/b/c")).unwrap();
        let hit = found(search(&t.0.join("a/b/c"), &[]).unwrap());
        assert_eq!(hit.holder, t.0);
        assert_eq!(hit.store, t.0.join(".checkpoints"));
        assert_eq!(hit.workspace_tree, None);
    }

    #[test]
    fn the_walk_never_looks_in_the_parent_of_home() {
        let t = Temp::new("home");
        // A store beside the "home" directory, not inside it.
        std::fs::create_dir_all(t.0.join(".checkpoints")).unwrap();
        std::fs::create_dir_all(t.0.join("home/work/app")).unwrap();
        let home = t.0.join("home");
        let homes = vec![Home::canonical(home.clone())];
        match search(&t.0.join("home/work/app"), &homes).unwrap() {
            Search::NotFound { stopped, .. } => {
                assert_eq!(stopped, Stopped::AboveHome(t.0.clone()))
            }
            other => panic!("climbed above home: {other:?}"),
        }
        // But a store in $HOME itself is found.
        std::fs::create_dir_all(home.join(".checkpoints")).unwrap();
        assert_eq!(
            found(search(&t.0.join("home/work/app"), &homes).unwrap()).holder,
            home
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_fallback_home_keeps_only_a_fully_qualified_spelling() {
        let t = Temp::new("fallback-home");
        let home = t.0.join("Profiles").join("alice");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(t.0.join("redirect")).unwrap();
        let root = strip_windows_verbatim(t.0.to_str().unwrap()).into_owned();
        let plain_home = PathBuf::from(format!(r"{root}\Profiles\alice"));
        // `redirect\..` is resolved lexically, as Windows opens it.
        let dotted = PathBuf::from(format!(r"{root}\redirect\..\Profiles\alice"));
        assert_eq!(windows_fallback_home(&dotted).unwrap(), plain_home);
        // A verbatim spelling is kept exactly.
        let verbatim = std::fs::canonicalize(&home).unwrap();
        assert_eq!(windows_fallback_home(&verbatim).unwrap(), verbatim);
        // `alice.` and `alice` are different directories: the verbatim
        // spelling of `alice.` keeps naming `alice.`, never `alice`.
        // Appended to the verbatim spelling itself, so a UNC TEMP works too.
        let mut dotted_name = verbatim.parent().unwrap().as_os_str().to_owned();
        dotted_name.push(r"\alice.");
        let dotted_name = PathBuf::from(dotted_name);
        std::fs::create_dir(&dotted_name).unwrap();
        let kept = windows_fallback_home(&dotted_name).unwrap();
        assert_eq!(kept, dotted_name);
        assert_ne!(
            identity(&kept),
            identity(&home),
            "{} must not be alice",
            kept.display()
        );
        assert!(!windows_path_matches(&home, Some(&verbatim), &kept, false));
        // A volume GUID spelling (on a local drive-letter volume) is kept
        // exactly, never rebased under the working directory.
        if let Some(volume) = volume_guid_spelling(&home) {
            assert_eq!(windows_fallback_home(&volume).unwrap(), volume);
        }
        // A relative, drive-relative, root-relative or missing home is not kept.
        assert!(windows_fallback_home(Path::new(r"Profiles\alice")).is_none());
        assert!(windows_fallback_home(Path::new("C:Profiles")).is_none());
        assert!(windows_fallback_home(Path::new(r"\Profiles\alice")).is_none());
        assert!(windows_fallback_home(&t.0.join("missing")).is_none());
    }

    /// The `\\?\Volume{GUID}\...` spelling of an existing directory on a
    /// local drive-letter volume, or `None` when the directory is not on one
    /// (a UNC temporary directory).
    #[cfg(windows)]
    fn volume_guid_spelling(dir: &Path) -> Option<PathBuf> {
        let plain = strip_windows_verbatim(std::fs::canonicalize(dir).unwrap().to_str().unwrap())
            .into_owned();
        let bytes = plain.as_bytes();
        if !(bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\')
        {
            return None;
        }
        let drive = &plain[..3];
        let out = std::process::Command::new("mountvol")
            .arg(drive)
            .arg("/L")
            .output()
            .unwrap();
        let volume = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(
            out.status.success() && volume.starts_with(r"\\?\Volume{"),
            "mountvol {drive} /L: {:?}, stdout {volume:?}, stderr {:?}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let spelled = PathBuf::from(format!("{volume}{}", &plain[3..]));
        assert!(spelled.is_dir(), "{}", spelled.display());
        Some(spelled)
    }

    #[test]
    fn windows_home_boundary_matching_handles_canonical_and_plain_fallback() {
        let canonical = true;
        let fallback = false;
        // Canonical path matches canonicalized home parent directly.
        assert!(windows_path_matches(
            Path::new(r"C:\Users"),
            Some(Path::new(r"\\?\C:\Users")),
            Path::new(r"\\?\C:\Users"),
            canonical,
        ));
        // Two canonical paths are compared exactly: a case-sensitive NTFS
        // directory can hold `Profiles` and `profiles` side by side.
        assert!(!windows_path_matches(
            Path::new(r"C:\work\profiles"),
            Some(Path::new(r"\\?\C:\work\profiles")),
            Path::new(r"\\?\C:\work\Profiles"),
            canonical,
        ));
        // A home kept by its plain spelling (its canonical path could not be
        // read) is matched by the folded comparison.
        assert!(windows_path_matches(
            Path::new(r"\\server\share\users"),
            Some(Path::new(r"\\?\UNC\server\share\users")),
            Path::new(r"\\SERVER\Share\Users"),
            fallback,
        ));
        // Distinct SMB servers never collide even if file ids could.
        assert!(!windows_path_matches(
            Path::new(r"\\server1\share\Users"),
            Some(Path::new(r"\\?\UNC\server1\share\Users")),
            Path::new(r"\\?\UNC\server2\share\Users"),
            canonical,
        ));
        // Fallback when `canonicalize` fails strips `\\?\` (and `\\?\UNC\`)
        // and compares case-insensitively.
        assert!(windows_path_matches(
            Path::new(r"c:\users"),
            None,
            Path::new(r"\\?\C:\Users"),
            canonical,
        ));
        assert!(windows_path_matches(
            Path::new("c:/users/"),
            None,
            Path::new(r"\\?\C:\Users"),
            canonical,
        ));
        assert!(windows_path_matches(
            Path::new(r"\\SERVER\Share\Users"),
            None,
            Path::new(r"\\?\UNC\server\share\users"),
            canonical,
        ));
        assert!(windows_path_matches(
            Path::new(r"C:\"),
            None,
            Path::new(r"\\?\C:\"),
            canonical,
        ));
        assert!(!windows_path_matches(
            Path::new(r"C:\Other"),
            None,
            Path::new(r"\\?\C:\Users"),
            canonical,
        ));
        assert!(!windows_path_matches(
            Path::new(r"C:\Users"),
            None,
            Path::new(r"\\?\Volume{0e1d}\Users"),
            canonical,
        ));
        // A volume GUID home kept by its own spelling is not canonical, even
        // though it starts with `\\?\`: it is compared by the folded key, and
        // its prefix is never stripped into a relative `Volume{...}` path.
        assert!(windows_path_matches(
            Path::new(r"\\?\Volume{0e1d}\profiles"),
            Some(Path::new(r"\\?\Volume{0e1d}\profiles")),
            Path::new(r"\\?\Volume{0E1D}\Profiles"),
            fallback,
        ));
        assert!(!windows_path_matches(
            Path::new(r"Volume{0e1d}\Profiles"),
            None,
            Path::new(r"\\?\Volume{0e1d}\Profiles"),
            fallback,
        ));
        assert!(!windows_path_matches(
            Path::new(r"C:\Profiles"),
            Some(Path::new(r"\\?\C:\Profiles")),
            Path::new(r"\\?\Volume{0e1d}\Profiles"),
            fallback,
        ));
        // The walked spelling is enough when the canonical one names the
        // volume by drive letter.
        assert!(windows_path_matches(
            Path::new(r"\\?\Volume{0e1d}\Profiles"),
            Some(Path::new(r"\\?\C:\Profiles")),
            Path::new(r"\\?\Volume{0e1d}\Profiles"),
            fallback,
        ));
    }

    #[test]
    fn a_retained_verbatim_home_keeps_a_trailing_dot_name_distinct() {
        // A home kept as `\\?\UNC\...\alice.` is compared by its folded
        // plain key, which keeps the trailing dot: `alice` is not that home.
        let home = Path::new(r"\\?\UNC\server\share\Profiles\alice.");
        assert!(!windows_path_matches(
            Path::new(r"\\server\share\Profiles\alice"),
            Some(Path::new(r"\\?\UNC\server\share\Profiles\alice")),
            home,
            false,
        ));
        assert!(windows_path_matches(
            Path::new(r"\\server\share\profiles"),
            None,
            Path::new(r"\\?\UNC\server\share\Profiles"),
            false,
        ));
    }

    #[test]
    fn only_reversible_verbatim_prefixes_are_stripped() {
        assert_eq!(strip_windows_verbatim(r"\\?\C:\Users"), r"C:\Users");
        assert_eq!(strip_windows_verbatim(r"\\?\c:\"), r"c:\");
        assert_eq!(
            strip_windows_verbatim(r"\\?\UNC\server\share\u"),
            r"\\server\share\u"
        );
        // A volume GUID path or a bare volume device keeps its prefix.
        assert_eq!(
            strip_windows_verbatim(r"\\?\Volume{0e1d}\Users"),
            r"\\?\Volume{0e1d}\Users"
        );
        assert_eq!(strip_windows_verbatim(r"\\?\C:"), r"\\?\C:");
        assert_eq!(strip_windows_verbatim(r"C:\Users"), r"C:\Users");
    }

    #[cfg(windows)]
    #[test]
    fn the_walk_from_a_plain_path_stops_above_a_canonicalized_home() {
        let t = Temp::new_plain("home-plain");
        std::fs::create_dir_all(t.0.join(".checkpoints")).unwrap();
        std::fs::create_dir_all(t.0.join("home").join("work").join("app")).unwrap();
        std::fs::create_dir_all(t.0.join("sibling").join("app")).unwrap();

        let plain_home = t.0.join("home");
        let plain_start = plain_home.join("work").join("app");
        let canonical_home = std::fs::canonicalize(&plain_home).unwrap();
        assert!(
            !plain_start.to_string_lossy().starts_with(r"\\?\"),
            "start must be a plain path: {}",
            plain_start.display()
        );
        assert!(
            canonical_home.to_string_lossy().starts_with(r"\\?\"),
            "home_dirs() canonicalizes to a verbatim path: {}",
            canonical_home.display()
        );

        let homes = [Home::canonical(canonical_home)];
        // Starting from a plain path inside home stops before home's parent.
        match search(&plain_start, &homes).unwrap() {
            Search::NotFound { stopped, .. } => {
                assert_eq!(stopped, Stopped::AboveHome(t.0.clone()))
            }
            other => panic!("climbed above home from plain path: {other:?}"),
        }
        // A sibling under home's parent stops at the same boundary.
        match search(&t.0.join("sibling").join("app"), &homes).unwrap() {
            Search::NotFound { stopped, .. } => {
                assert_eq!(stopped, Stopped::AboveHome(t.0.clone()))
            }
            other => panic!("climbed above home parent from sibling: {other:?}"),
        }
        // A store in home itself is found, refused from below, and allowed from home.
        std::fs::create_dir_all(plain_home.join(".checkpoints")).unwrap();
        let hit = found(search(&plain_start, &homes).unwrap());
        assert_eq!(hit.holder, plain_home);
        assert!(home_store_refusal(&hit, &plain_start, &homes).is_some());
        let at_home = found(search(&plain_home, &homes).unwrap());
        assert_eq!(at_home.holder, plain_home);
        assert!(home_store_refusal(&at_home, &plain_home, &homes).is_none());
    }

    #[test]
    fn windows_home_store_matches_fallback_spellings_without_identity() {
        let home = Home {
            path: PathBuf::from(r"C:\Users\alice"),
            canonical: false,
        };
        assert!(windows_holder_is_home(
            Path::new(r"\\?\C:\Users\Alice"),
            None,
            &[home],
        ));
        let home = Home::canonical(PathBuf::from(r"\\?\UNC\server\one\alice"));
        assert!(!windows_holder_is_home(
            Path::new(r"\\server\two\alice"),
            Some(Path::new(r"\\?\UNC\server\two\alice")),
            &[home],
        ));
    }

    #[test]
    fn home_candidates_must_be_absolute_before_canonicalization() {
        let mut candidates = vec![PathBuf::from(".")];
        #[cfg(windows)]
        candidates.extend([PathBuf::from("C:"), PathBuf::from(r"\Users\alice")]);
        candidates.push(PathBuf::from(".."));
        assert!(resolve_homes(candidates).is_empty());
    }

    #[test]
    fn a_workspace_marker_on_the_way_up_is_reported() {
        let t = Temp::new("marker");
        std::fs::create_dir_all(t.0.join(".checkpoints")).unwrap();
        std::fs::create_dir_all(t.0.join("trees/ws1/src")).unwrap();
        std::fs::write(t.0.join("trees/ws1").join(WORKSPACE_MARKER), "{}").unwrap();
        let hit = found(search(&t.0.join("trees/ws1/src"), &[]).unwrap());
        assert_eq!(hit.holder, t.0);
        assert_eq!(hit.workspace_tree, Some(t.0.join("trees/ws1")));
    }

    #[test]
    fn a_store_in_home_or_at_a_filesystem_root_is_not_adopted_from_below() {
        let found = |holder: &str| Found {
            holder: PathBuf::from(holder),
            store: PathBuf::from(holder).join(".checkpoints"),
            workspace_tree: None,
        };
        let homes = vec![Home::canonical(PathBuf::from("/home/u"))];
        let refused = |holder: &str, cwd: &str| {
            home_store_refusal(&found(holder), Path::new(cwd), &homes).is_some()
        };
        assert!(refused("/home/u", "/home/u/code/new"));
        assert!(refused("/", "/srv/app"));
        // From the directory itself, or a project's own store, nothing is said.
        assert!(!refused("/home/u", "/home/u"));
        assert!(!refused("/", "/"));
        assert!(!refused("/home/u/app", "/home/u/app/src"));
        // With no home known at all nothing can be told apart: refused too,
        // except from the store's own directory.
        assert!(home_store_refusal(&found("/home/u"), Path::new("/home/u/x"), &[]).is_some());
        assert!(home_store_refusal(&found("/home/u"), Path::new("/home/u"), &[]).is_none());
    }

    #[test]
    fn a_nearest_dot_checkpoints_that_is_not_a_store_still_ends_the_search_there() {
        // The caller opens it and refuses; the walk does not skip past it to
        // an outer project's store.
        let t = Temp::new("stray");
        std::fs::create_dir_all(t.0.join(".checkpoints")).unwrap();
        std::fs::create_dir_all(t.0.join("inner/.checkpoints")).unwrap();
        let hit = found(search(&t.0.join("inner"), &[]).unwrap());
        assert_eq!(hit.holder, t.0.join("inner"));
    }
}
