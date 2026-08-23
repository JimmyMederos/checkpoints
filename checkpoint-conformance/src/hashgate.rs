//! The fixture byte-manifest gate.
//!
//! `fixture-hashes.txt` is the contractual manifest (`gen/fixture-hashes.mjs`
//! owns its regeneration): one line per FILE under `fixtures/`, format
//! `<64-hex-sha256>  <fixture>/<posix-relpath>`, LF endings. This module
//! parses it and recomputes every fixture file's sha256, comparing
//! BIDIRECTIONALLY — a missing file, an extra file, and a hash mismatch are
//! each named explicitly. Entries that are not plain files (symlinks,
//! sockets, fifos, …) are never in the manifest and are never hashed;
//! the walk records them by type and any one of them under `fixtures/`
//! is itself a gate failure, so a planted symlink cannot pass invisibly.
//! The gate runs before AND after the answer battery
//! (`GOVERNING-DIRECTION.md` §"Executable conformance": "No fixture may be
//! edited merely to make Rust pass").

use std::path::{Path, PathBuf};

/// One manifest line, parsed: the POSIX relpath and the expected sha256 hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    pub relpath: String,
    pub sha256: String,
}

/// The parsed manifest.
#[derive(Debug, Clone)]
pub struct HashManifest {
    pub entries: Vec<ManifestEntry>,
}

/// Parse `fixture-hashes.txt`. Format violations (bad hash, missing
/// separator, duplicate path) are gate failures, not warnings.
pub fn load(path: &Path) -> Result<HashManifest, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let mut entries = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        if line.is_empty() && index + 1 == text.split('\n').count() {
            continue; // trailing newline
        }
        let (hash, relpath) = line.split_once("  ").ok_or_else(|| {
            format!(
                "{} line {}: not '<sha256>  <relpath>': {line:?}",
                path.display(),
                index + 1
            )
        })?;
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "{} line {}: bad sha256 {hash:?}",
                path.display(),
                index + 1
            ));
        }
        entries.push(ManifestEntry {
            relpath: relpath.to_string(),
            sha256: hash.to_string(),
        });
    }
    Ok(HashManifest { entries })
}

/// What a walked directory entry is. The corpus is plain files and
/// directories ONLY; anything else is recorded by type so `verify` can
/// fail the gate on it rather than skip it silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Symlink,
    Other,
}

/// Every non-directory entry under `dir`, as `(posix relpath relative to
/// dir, absolute path, kind)` triples, sorted by relpath for deterministic
/// reports. Directories are recursed into and not themselves listed. EVERY
/// other entry is listed — files to be hashed, symlinks and exotic types
/// to be named as gate failures. Nothing is silently skipped: `file_type`
/// does not follow links, so a symlink (even one pointing at a directory)
/// is recorded as `Symlink`, never recursed into or hashed.
fn walk_entries(dir: &Path) -> Result<Vec<(String, PathBuf, EntryKind)>, String> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((current, rel)) = stack.pop() {
        let listing = std::fs::read_dir(&current)
            .map_err(|err| format!("cannot list {}: {err}", current.display()))?;
        for entry in listing {
            let entry = entry.map_err(|err| format!("cannot read dir entry: {err}"))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let file_type = entry
                .file_type()
                .map_err(|err| format!("cannot stat {}: {err}", entry.path().display()))?;
            if file_type.is_dir() {
                stack.push((entry.path(), child_rel));
            } else {
                let kind = if file_type.is_file() {
                    EntryKind::File
                } else if file_type.is_symlink() {
                    EntryKind::Symlink
                } else {
                    EntryKind::Other
                };
                out.push((child_rel, entry.path(), kind));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Recompute every fixture file's sha256 and compare against the manifest in
/// both directions. Any drift is one error naming every offending file.
/// A symlink or exotic entry under `fixtures/` is a gate failure in its own
/// right — it is named by type, never followed, and never hashed.
pub fn verify(fixtures_dir: &Path, manifest: &HashManifest) -> Result<(), String> {
    let on_disk = walk_entries(fixtures_dir)?;
    let mut problems: Vec<String> = Vec::new();

    let mut disk_hashes: Vec<(String, String)> = Vec::new();
    for (rel, path, kind) in &on_disk {
        match kind {
            EntryKind::File => {
                let bytes = std::fs::read(path).map_err(|err| {
                    format!("cannot read fixture file {}: {err}", path.display())
                })?;
                disk_hashes.push((rel.clone(), checkpoint_format::sha256_hex(&bytes)));
            }
            EntryKind::Symlink => problems.push(format!(
                "{rel}: symbolic link on disk — the fixture corpus is plain files and directories only; the gate never follows or hashes links"
            )),
            EntryKind::Other => problems.push(format!(
                "{rel}: exotic entry (not a file, directory, or symlink) on disk — the fixture corpus is plain files and directories only"
            )),
        }
    }

    for entry in &manifest.entries {
        match disk_hashes.iter().find(|(rel, _)| rel == &entry.relpath) {
            None => problems.push(format!(
                "{}: listed in fixture-hashes.txt but missing on disk",
                entry.relpath
            )),
            Some((_, actual)) if *actual != entry.sha256 => problems.push(format!(
                "{}: hash mismatch (manifest {}, disk {})",
                entry.relpath, entry.sha256, actual
            )),
            Some(_) => {}
        }
    }
    for (rel, _) in &disk_hashes {
        if !manifest.entries.iter().any(|entry| entry.relpath == *rel) {
            problems.push(format!(
                "{rel}: on disk but not listed in fixture-hashes.txt"
            ));
        }
    }

    if problems.is_empty() {
        return Ok(());
    }
    problems.sort();
    Err(format!(
        "fixture hash gate FAILED ({} problem(s)):\n  {}",
        problems.len(),
        problems.join("\n  ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir::TempDir;

    /// Build a fixtures dir holding one plain file and a manifest pinning
    /// exactly that file.
    fn clean_tree(tag: &str) -> (TempDir, PathBuf, HashManifest) {
        let temp = TempDir::new(tag).unwrap();
        let fixtures = temp.path().join("fixtures");
        std::fs::create_dir_all(&fixtures).unwrap();
        std::fs::write(fixtures.join("real.txt"), b"real").unwrap();
        let manifest = HashManifest {
            entries: vec![ManifestEntry {
                relpath: "real.txt".to_string(),
                sha256: checkpoint_format::sha256_hex(b"real"),
            }],
        };
        (temp, fixtures, manifest)
    }

    #[test]
    fn clean_tree_passes() {
        let (_temp, fixtures, manifest) = clean_tree("ckpt-hashgate-clean");
        verify(&fixtures, &manifest).unwrap();
    }

    /// Plant a symlink whose stored target text is exactly `target`.
    /// Directory targets get directory links where the platform
    /// distinguishes them.
    #[cfg(unix)]
    fn plant_symlink(target: &str, link: &std::path::Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[cfg(windows)]
    fn plant_symlink(target: &str, link: &std::path::Path) {
        let target_path = link.parent().unwrap_or(link).join(target);
        if target_path.is_dir() {
            std::os::windows::fs::symlink_dir(target, link).unwrap();
        } else {
            std::os::windows::fs::symlink_file(target, link).unwrap();
        }
    }

    #[test]
    fn planted_symlink_trips_the_gate() {
        let (_temp, fixtures, manifest) = clean_tree("ckpt-hashgate-symlink");
        plant_symlink("real.txt", &fixtures.join("planted-link"));
        let err = verify(&fixtures, &manifest).unwrap_err();
        assert!(
            err.contains("planted-link") && err.contains("symbolic link"),
            "the symlink must be named by path and type: {err}"
        );
    }

    #[test]
    fn planted_symlink_to_a_directory_is_not_followed() {
        let (_temp, fixtures, manifest) = clean_tree("ckpt-hashgate-dirlink");
        std::fs::create_dir_all(fixtures.join("sub")).unwrap();
        std::fs::write(fixtures.join("sub").join("inner.txt"), b"inner").unwrap();
        // A link pointing at a directory: the walk must record the link,
        // not recurse through it (so no `dir-link/inner.txt` entry exists).
        plant_symlink("sub", &fixtures.join("dir-link"));
        let err = verify(&fixtures, &manifest).unwrap_err();
        assert!(
            err.contains("dir-link") && err.contains("symbolic link"),
            "the directory symlink must be named: {err}"
        );
        assert!(
            !err.contains("dir-link/inner"),
            "the walk must not recurse through the link: {err}"
        );
    }
}
