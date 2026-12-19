//! What the engine reads once and writes into the record: the totals of a
//! rescue, the git facts a restore needs, the registration to clean up.

use super::super::vcs::{Storage, VcsReclaim};
use super::*;

/// The report of a reclaim that had finished before.
pub(super) fn already(record: Record) -> ReclaimReport {
    let info = record.reclaim.clone();
    ReclaimReport {
        rescue_head: record.rescue_head.clone().unwrap_or_default(),
        rescue_checkpoint: info.as_ref().and_then(|i| i.rescue_checkpoint.clone()),
        bytes_freed: info.as_ref().and_then(|i| i.bytes_freed).unwrap_or(0),
        record,
        already_reclaimed: true,
        resumed: false,
        wrote_checkpoint: false,
        delta_rescues: 0,
        objects_verified: 0,
        bytes_verified: 0,
    }
}

/// Files and bytes the manifest of `checkpoint` holds (what `saved_files`
/// and `saved_bytes` count).
pub(crate) fn manifest_totals(store: &Path, checkpoint: &str) -> Option<(u64, u64)> {
    let manifest = load_manifest(&StoreReader::new(store), checkpoint).ok()?;
    Some(totals_of(&manifest))
}

/// The entries of `manifest` and the bytes of its files.
pub(crate) fn totals_of(manifest: &checkpoint_reconcile::manifest::TreeManifest) -> (u64, u64) {
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    for entry in manifest.entries() {
        files += 1;
        if let ManifestEntry::File { size, .. } = entry {
            bytes = bytes.saturating_add(size.unwrap_or(0));
        }
    }
    (files, bytes)
}

/// How the note on a reclaim whose rescue is split over two checkpoints
/// begins (`ws restore` refuses such a rescue rather than restore half).
pub(crate) const SPLIT_RESCUE_NOTE: &str = "files changed after the rescue was verified and";

/// The git facts `ws restore` needs to put version control back: the
/// layout, the branch and commit, the shared repository, and for a
/// standalone clone the URL of `origin` (best effort).
pub(super) fn git_record_for(vcs: &VcsReclaim, root: &Path) -> Option<crate::registry::GitRecord> {
    let VcsReclaim::Git(git) = vcs else {
        return None;
    };
    let layout = match (git.storage, git.linked) {
        (Storage::InsideTree, _) => "standalone_clone",
        (Storage::Outside, true) => "linked_worktree",
        (Storage::Outside, false) => "external_repository",
    };
    let remote = (git.storage == Storage::InsideTree)
        .then(|| crate::git::run(root, &["config", "--get", "remote.origin.url"]).ok())
        .flatten()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|url| !url.is_empty());
    Some(crate::registry::GitRecord {
        layout: layout.to_string(),
        branch: git.branch.clone(),
        head: git.head.clone(),
        common_dir: Some(git.common_dir.to_string_lossy().into_owned()),
        remote,
    })
}

pub(super) fn cleanup_for(vcs: &VcsReclaim, root: &Path) -> Option<VcsCleanup> {
    let VcsReclaim::Git(git) = vcs else {
        return None;
    };
    if git.storage != Storage::Outside || !git.linked {
        return None;
    }
    Some(VcsCleanup {
        kind: "git-worktree".to_string(),
        admin_dir: git.git_dir.to_string_lossy().into_owned(),
        common_dir: git.common_dir.to_string_lossy().into_owned(),
        gitdir_expect: root.join(".git").to_string_lossy().into_owned(),
        state: "pending".to_string(),
        detail: None,
    })
}

/// What the record says of the named data streams the plan told of.
pub(super) fn streams_planned(plan: &ReclaimPlan) -> Option<String> {
    let told = plan.named_streams.as_ref()?.sentence()?;
    Some(format!("before the delete, {told}"))
}

/// The record says how many entries were deleted with named data streams, by
/// every run of this reclaim (`now`: by this one, if it deleted).
pub(super) fn streams_finished(info: &mut ReclaimInfo, now: Option<u64>) {
    let Some(streams) = info.streams.as_mut() else {
        return;
    };
    streams.end(now);
    if let Some(note) = streams.sentence() {
        info.add_note(&note);
    }
}

/// `now` plus `after`, as the registry writes times.
pub(super) fn iso_after(after: std::time::Duration) -> String {
    let ms = std::time::SystemTime::now()
        .checked_add(after)
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(i64::MAX, |d| {
            i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
        });
    checkpoint_store::iso_ms_utc(ms)
}
