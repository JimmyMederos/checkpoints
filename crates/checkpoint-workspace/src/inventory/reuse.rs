//! Invalidation hints for the read-only, time-limited status report. These
//! checks can save a full Git inspection, never authorize an operation.
use super::*;
use checkpoint_fs::EntryKind;

/// Include local remote-tracking refs and the main checkout's HEAD in the
/// report key. A fetch or a new main commit can change many rows at once.
pub fn reference_key(project: &Project) -> Option<String> {
    let refs = evidence::run(&project.dir, &["show-ref", "--head"]).ok()?;
    if refs.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(refs);
    for path in [
        project.dir.join(IGNORE_FILE),
        project.common.join("config"),
        project.common.join("info/exclude"),
    ] {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => stamp(&mut hash, path.to_str()?, &m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    Some(sha256_hex(&hash.finalize()))
}

/// Check the full hierarchy, including ignored paths. A directory timestamp
/// alone misses writes to existing files. Use the *start* of the original
/// inspection and never slide this boundary forward on a cache hit.
pub fn quiet_since(project: &Project, tree: &Path, since: SystemTime) -> bool {
    let check = || {
        let link = worktree::linked(tree).ok()??;
        if link.common != project.common || link.id.is_some() {
            return None;
        }
        let mut budget = WalkBudgets::default();
        for dir in [tree, &link.git_dir] {
            let meta = fs::symlink_metadata(dir).ok()?;
            if !meta.is_dir() || changed(&meta) >= since {
                return None;
            }
            let held = PlatformRootedDir::open(dir).ok()?;
            unchanged(
                &held,
                since.duration_since(UNIX_EPOCH).ok()?.as_nanos() as i128,
                &mut budget,
                0,
            )?;
        }
        Some(())
    };
    check().is_some()
}

fn unchanged(
    dir: &PlatformRootedDir,
    before: i128,
    budget: &mut WalkBudgets,
    depth: usize,
) -> Option<()> {
    if depth > budget.max_depth {
        return None;
    }
    let entries = dir.root_entries().ok()?;
    budget.max_entries = budget.max_entries.checked_sub(entries.len() as u64)?;
    for entry in entries {
        let name = entry.name.to_str()?;
        let meta = dir.metadata(name).ok()??;
        if meta.facts?.ctime_ns? >= before {
            return None;
        }
        if meta.kind == EntryKind::Dir {
            unchanged(
                &dir.open_child_root_no_xdev(name).ok()?,
                before,
                budget,
                depth + 1,
            )?;
        }
    }
    Some(())
}
