//! Relative-path validation — the C5 gate.
//!
//! Every path the engine hands to a [`RootedDir`](crate::RootedDir) is
//! validated here BEFORE any syscall: a string that fails validation never
//! reaches the filesystem, so `..`, absolute, drive-relative, and UNC-shaped
//! input cannot reach a resolver even by accident. Validation is
//! cross-platform-aware on purpose: the same rules apply on every OS, so a
//! path minted on Linux cannot become drive-shaped or backslash-separated
//! when the same store is later opened on Windows (FS-THREAT-MODEL A7).

use checkpoint_format::CheckpointError;
use std::path::{Component, Path, PathBuf};

use crate::error::path_invalid;

/// Maximum number of path components in one operation (the per-operation
/// traversal ceiling of FS-THREAT-MODEL §8 B6);
/// 512 components is deeper than any layout this engine mints (CAS shards are
/// 2 levels) while keeping hostile recursion bounded.
pub const MAX_PATH_COMPONENTS: usize = 512;

/// Lexically absolutize and collapse `.`/`..` without touching the
/// filesystem (`path.resolve`-style boundary math).
pub fn lexical_resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// POSIX-spelled lexical path of `candidate` beneath `root`; `None` when
/// outside and `Some("")` when equal to the root.
pub fn relative_posix_prefix(root: &Path, candidate: &Path) -> Option<String> {
    let rel = lexical_resolve(candidate)
        .strip_prefix(lexical_resolve(root))
        .ok()?
        .to_path_buf();
    Some(
        rel.components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// Validate `path` as a relative path and return its components.
///
/// Refuses (`fs/path-invalid`): empty paths, absolute paths, `..`/`.`
/// components, empty components (so `//` and trailing `/`), NUL bytes,
/// backslashes anywhere (a separator on Windows, a landmine elsewhere),
/// drive-letter shapes (`C:`, `C:\`, `c:relative`), UNC shapes, Windows
/// reserved device names, and components ending in a dot or space (win32
/// strips them, which would alias two distinct validated paths to one file).
pub fn validate_rel_path(path: &str) -> Result<Vec<String>, CheckpointError> {
    if path.is_empty() {
        return Err(path_invalid(path, "empty path"));
    }
    if path.starts_with('/') {
        return Err(path_invalid(path, "absolute path"));
    }
    if path.starts_with("\\\\") || path.starts_with("//") {
        return Err(path_invalid(path, "UNC-shaped path"));
    }
    let components: Vec<&str> = path.split('/').collect();
    if components.len() > MAX_PATH_COMPONENTS {
        return Err(path_invalid(path, "too many components"));
    }
    for (index, component) in components.iter().enumerate() {
        validate_component(path, component, index == 0)?;
    }
    Ok(components.iter().map(|s| (*s).to_string()).collect())
}

/// Validate ONE new component that a handle-relative walk is about to use,
/// where `path` is the full relative path it extends (for the error) and
/// `parent_depth` the number of components already validated above it.
/// Exactly the checks [`validate_rel_path`] applies to every component, so
/// a walk that validates each name once as it meets it accepts and refuses
/// the same set of paths as validating each full path again would.
pub fn validate_child_name(
    path: &str,
    name: &str,
    parent_depth: usize,
) -> Result<(), CheckpointError> {
    if parent_depth >= MAX_PATH_COMPONENTS {
        return Err(path_invalid(path, "too many components"));
    }
    validate_component(path, name, parent_depth == 0)
}

fn validate_component(path: &str, component: &str, first: bool) -> Result<(), CheckpointError> {
    if component.is_empty() {
        return Err(path_invalid(path, "empty component"));
    }
    if component == ".." {
        return Err(path_invalid(path, "parent-directory component"));
    }
    if component == "." {
        return Err(path_invalid(path, "current-directory component"));
    }
    if component.contains('/') {
        return Err(path_invalid(path, "slash in component"));
    }
    if component.contains('\\') {
        return Err(path_invalid(path, "backslash in component"));
    }
    if component.contains('\0') {
        return Err(path_invalid(path, "NUL byte in component"));
    }
    if component.contains(':') {
        // A colon anywhere is legal on POSIX but drive-relative (`c:foo`) or
        // ADS-shaped (`file:stream`) on Windows; the engine never mints one.
        return Err(path_invalid(path, "colon in component"));
    }
    if first && looks_like_drive_prefix(component) {
        return Err(path_invalid(path, "drive-letter component"));
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Err(path_invalid(path, "trailing dot/space in component"));
    }
    if crate::ntfs::is_reserved_device_name(component) {
        return Err(path_invalid(path, "reserved device name"));
    }
    Ok(())
}

/// `C` / `C:`-style drive shapes (the bare letter case is caught because a
/// drive-relative path always carries `:`; a lone `C` is a fine name).
fn looks_like_drive_prefix(component: &str) -> bool {
    let bytes = component.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(path: &str) {
        assert!(validate_rel_path(path).is_ok(), "expected ok: {path:?}");
    }

    fn bad(path: &str) {
        let err = validate_rel_path(path).expect_err(&format!("expected refusal: {path:?}"));
        assert_eq!(err.code, "fs/path-invalid", "wrong code for {path:?}");
    }

    #[test]
    fn accepts_ordinary_relative_paths() {
        ok("objects/ab/abcdef");
        ok("heads/main.json");
        ok("a");
        ok("café/naïve/文件");
        ok("name-with-dashes_and.underscores");
    }

    #[test]
    fn refuses_traversal_and_absolute_shapes() {
        bad("");
        bad("..");
        bad("../store");
        bad("a/../b");
        bad("a/./b");
        bad("/etc/passwd");
        bad("a//b");
        bad("a/");
        bad("\\\\server\\share");
        bad("//server/share");
        bad("C:\\Users\\x");
        bad("C:/Users/x");
        bad("c:relative");
        bad("a\\b");
        bad("nul\0byte");
    }

    #[test]
    fn refuses_windows_reserved_and_aliasing_shapes() {
        bad("CON");
        bad("con");
        bad("aux.txt");
        bad("com1");
        bad("LPT9.json");
        bad("trailing.");
        bad("trailing ");
        bad("has:colon");
    }

    #[test]
    fn refuses_spaced_console_and_superscript_device_names() {
        for reserved in [
            "CON .txt",
            "NUL   .json",
            "COM1 .txt",
            "lpt9  .log",
            "CONIN$",
            "conin$.txt",
            "CONIN$ .txt",
            "CONOUT$",
            "conout$.json",
            "conout$  .log",
            "COM\u{00B9}",
            "COM\u{00B2}",
            "COM\u{00B3}",
            "com\u{00B9}.txt",
            "com\u{00B2} .txt",
            "LPT\u{00B9}",
            "LPT\u{00B2}",
            "LPT\u{00B3}",
            "lpt\u{00B3}.json",
            "lpt\u{00B9} .json",
        ] {
            bad(reserved);
            bad(&format!("dir/{reserved}"));
            let err = validate_child_name(reserved, reserved, 0)
                .expect_err(&format!("expected child refusal: {reserved:?}"));
            assert_eq!(err.code, "fs/path-invalid", "wrong code for {reserved:?}");
        }
        for allowed in [
            "COM0",
            "COM10",
            "COM\u{2074}",
            "CONIN",
            "CONOUT",
            "console.txt",
            "con x.txt",
            " CON.txt",
        ] {
            ok(allowed);
            assert!(
                validate_child_name(allowed, allowed, 0).is_ok(),
                "expected ok: {allowed:?}"
            );
        }
    }

    #[test]
    fn refuses_excessive_depth() {
        let deep = vec!["d"; MAX_PATH_COMPONENTS + 1].join("/");
        bad(&deep);
        let at_limit = vec!["d"; MAX_PATH_COMPONENTS].join("/");
        ok(&at_limit);
    }
}
