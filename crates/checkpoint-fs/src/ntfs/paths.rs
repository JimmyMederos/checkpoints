//! One way to ask whether two paths name one place (docs/HAZARDS.md W31).
//!
//! On Windows `std::fs::canonicalize` returns the verbatim form
//! (`\\?\C:\x`), the long name of every 8.3 alias, and each name in the case
//! it has on disk. A path a person typed, a path git printed (`C:/x`) and a
//! path a record kept are plain. Comparing a canonical path with any of those
//! byte for byte says "different places" for one place: a check that looks
//! for the store inside a tree then misses it (fails open), and a check that
//! the tree is git's own top level refuses every tree (fails closed).
//!
//! - [`real_path`]: where a path leads, every link resolved, in the plain form
//!   wherever the plain form names the same file (verbatim otherwise).
//! - [`same_path`] and [`path_within`]: compare two paths as the filesystem
//!   compares names. On Windows a drive or share prefix matches its verbatim
//!   spelling and every name is compared through [`super::fold_for_ntfs`]
//!   (NTFS is case-insensitive, and a case-sensitive directory is refused
//!   where it matters); elsewhere names compare byte for byte.
//!
//! Neither comparison touches the disk or expands a short name: give them two
//! [`real_path`]s, or a real path and a path that was real when it was
//! recorded.

use std::io;
use std::path::{Path, PathBuf};

/// Where `path` leads (`std::fs::canonicalize`), in the plain form on
/// Windows where the plain form names the same file
/// ([`super::plain_from_verbatim`]), else kept verbatim: unlike
/// [`super::canonicalize_plain`] this never refuses, because the result is
/// for comparing, and [`same_path`] reads both forms alike.
pub fn real_path(path: &Path) -> io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    if cfg!(windows) {
        if let Some(plain) = real.to_str().and_then(super::plain_from_verbatim) {
            return Ok(PathBuf::from(plain));
        }
    }
    Ok(real)
}

/// Do `a` and `b` name one place, compared as this platform's filesystem
/// compares names (see the module comment)? Lexical: links and short names
/// are not resolved here.
pub fn same_path(a: &Path, b: &Path) -> bool {
    a == b || compare(a, b, true)
}

/// Is `path` `base` itself or a path beneath it, compared as [`same_path`]
/// compares?
pub fn path_within(path: &Path, base: &Path) -> bool {
    path.starts_with(base) || compare(path, base, false)
}

/// `path` against `base`, component by component: all of `base` must match
/// the start of `path`, and with `whole` nothing of `path` may be left.
#[cfg(windows)]
fn compare(path: &Path, base: &Path, whole: bool) -> bool {
    let mut path = path
        .components()
        .filter(|c| *c != std::path::Component::CurDir);
    let matched = base
        .components()
        .filter(|c| *c != std::path::Component::CurDir)
        .all(|want| path.next().is_some_and(|got| same_component(got, want)));
    matched && (!whole || path.next().is_none())
}

#[cfg(not(windows))]
fn compare(_path: &Path, _base: &Path, _whole: bool) -> bool {
    // `==` and `starts_with` already compare by component.
    false
}

#[cfg(windows)]
fn same_component(got: std::path::Component<'_>, want: std::path::Component<'_>) -> bool {
    use std::path::{Component, Prefix};
    match (got, want) {
        (Component::Normal(a), Component::Normal(b)) => same_name(a, b),
        (Component::Prefix(a), Component::Prefix(b)) => match (a.kind(), b.kind()) {
            (
                Prefix::Disk(a) | Prefix::VerbatimDisk(a),
                Prefix::Disk(b) | Prefix::VerbatimDisk(b),
            ) => a.eq_ignore_ascii_case(&b),
            (
                Prefix::UNC(a_host, a_share) | Prefix::VerbatimUNC(a_host, a_share),
                Prefix::UNC(b_host, b_share) | Prefix::VerbatimUNC(b_host, b_share),
            ) => same_name(a_host, b_host) && same_name(a_share, b_share),
            (Prefix::Verbatim(a), Prefix::Verbatim(b)) => same_name(a, b),
            (a, b) => a == b,
        },
        (a, b) => a == b,
    }
}

#[cfg(windows)]
fn same_name(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a == b
        || match (a.to_str(), b.to_str()) {
            (Some(a), Some(b)) => super::same_name_any_case(a, b),
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_and_nested_paths_compare_on_every_platform() {
        let base = std::env::temp_dir();
        assert!(same_path(&base, &base));
        assert!(path_within(&base.join("a").join("b"), &base));
        assert!(path_within(&base, &base));
        assert!(!path_within(&base, &base.join("a")));
        assert!(!same_path(&base.join("a"), &base.join("b")));
        // A name that only starts like the base is not inside it.
        assert!(!path_within(&base.join("ab"), &base.join("a")));
    }

    #[cfg(not(windows))]
    #[test]
    fn elsewhere_letter_case_is_another_name() {
        assert!(!same_path(Path::new("/x/Proj"), Path::new("/x/proj")));
        assert!(!path_within(Path::new("/x/Proj/a"), Path::new("/x/proj")));
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_and_plain_spellings_of_one_place_are_one_place() {
        let cases = [
            (r"\\?\C:\Users\me\proj", r"C:\Users\me\proj"),
            (r"C:\Users\ME\Proj", r"c:\users\me\proj"),
            (r"\\?\UNC\host\share\x", r"\\HOST\share\X"),
            (r"C:/Users/me/proj", r"C:\Users\me\proj"),
            (r"C:\Users\me\.\proj", r"C:\Users\me\proj"),
            // NTFS pairs Σ with σ everywhere; str::to_lowercase does not.
            (r"C:\ΑΣ", r"C:\ασ"),
        ];
        for (a, b) in cases {
            assert!(same_path(Path::new(a), Path::new(b)), "{a} vs {b}");
            assert!(path_within(Path::new(a), Path::new(b)), "{a} within {b}");
        }
        assert!(path_within(
            Path::new(r"\\?\C:\Users\me\proj\.checkpoints"),
            Path::new(r"C:\users\me\PROJ")
        ));
        assert!(!same_path(Path::new(r"C:\a"), Path::new(r"D:\a")));
        assert!(!path_within(
            Path::new(r"C:\Users\me\project"),
            Path::new(r"C:\Users\me\proj")
        ));
        assert!(!same_path(
            Path::new(r"C:\Users\me\proj\x"),
            Path::new(r"C:\Users\me\proj")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn the_real_path_is_plain_and_expands_a_short_name() {
        let base = std::env::temp_dir().join(format!("ckpt-real-path-{}", std::process::id()));
        let long = base.join("a long folder name");
        std::fs::create_dir_all(&long).unwrap();
        let _guard = checkpoint_testdir::TestDir::adopt(&base);
        let real = real_path(&long).unwrap();
        assert!(
            !real.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            real.display()
        );
        assert!(same_path(&real, &std::fs::canonicalize(&long).unwrap()));
        // In another case it leads to the same place, spelled as on disk.
        let upper = PathBuf::from(long.to_string_lossy().to_uppercase());
        assert!(same_path(&real_path(&upper).unwrap(), &real));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
