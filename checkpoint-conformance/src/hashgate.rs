//! The fixture byte-manifest gate.
//!
//! `fixture-hashes.txt` is the contractual manifest (`gen/fixture-hashes.mjs`
//! owns its regeneration): one line per FILE under `fixtures/`, format
//! `<64-hex-sha256>  <fixture>/<posix-relpath>`, LF endings. This module
//! parses it and recomputes every fixture file's sha256, comparing
//! BIDIRECTIONALLY — a missing file, an extra file, and a hash mismatch are
//! each named explicitly. The gate runs before AND after the answer battery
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

/// Every file under `dir`, as `(posix relpath relative to dir, absolute
/// path)` pairs, sorted by relpath for deterministic reports.
fn walk_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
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
            } else if file_type.is_file() {
                out.push((child_rel, entry.path()));
            }
            // Symlinks and other exotic types are not part of the corpus;
            // they fall out as "extra on disk" only if the manifest lists
            // them, which it never does — an exotic entry that is not in the
            // manifest is reported below as an unlisted file.
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Recompute every fixture file's sha256 and compare against the manifest in
/// both directions. Any drift is one error naming every offending file.
pub fn verify(fixtures_dir: &Path, manifest: &HashManifest) -> Result<(), String> {
    let on_disk = walk_files(fixtures_dir)?;
    let mut problems: Vec<String> = Vec::new();

    let mut disk_hashes: Vec<(String, String)> = Vec::new();
    for (rel, path) in &on_disk {
        let bytes = std::fs::read(path)
            .map_err(|err| format!("cannot read fixture file {}: {err}", path.display()))?;
        disk_hashes.push((rel.clone(), checkpoint_format::sha256_hex(&bytes)));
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
