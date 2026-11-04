//! Fresh rooted content hashing with historical rows recorded afterward.

use std::path::Path;

use super::{
    default_threads, now_ns, run_ordered, Learned, StatCache, StatCacheOptions, StatStamp,
};

/// The stat tuple of the regular file at `root_path`/`rel`, by ONE
/// path-based lstat (no handle, no per-component opens). This is a metadata
/// observation for recording historical rows, never proof of content or
/// path authority. Every byte read goes through the rooted authority.
pub fn probe_stamp(root_path: &Path, rel: &str) -> Option<StatStamp> {
    let mut path = root_path.to_path_buf();
    path.extend(rel.split('/'));
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_file().then(|| StatStamp::of(&meta)).flatten()
}

/// The per-path result of [`hash_files_cached`].
pub type HashOutcome = Result<Option<String>, checkpoint_format::CheckpointError>;

/// Hash many files for OBSERVATION (diff): stream under `budget`, nothing
/// retained. EVERY file streams through the rooted authority's own
/// `hash_file_streaming` under the current budget on a bounded pool of
/// threads. Metadata-only digest acceptance is never allowed. Results come
/// back in `paths` order. Changed historical rows are persisted best-effort.
///
/// A row is recorded only when the stat tuple observed by lstat BEFORE
/// the read equals the tuple observed by lstat AFTER it, and the
/// number of bytes hashed equals the size in that tuple.
pub fn hash_files_cached<D>(
    root_path: &Path,
    root: &checkpoint_fs::RootedDir<D>,
    paths: &[String],
    budget: checkpoint_fs::ByteBudget,
    root_identity: &str,
    options: Option<&StatCacheOptions>,
) -> Vec<HashOutcome>
where
    D: checkpoint_fs::backend::DirHandle + Sync,
{
    hash_files_cached_stamped(root_path, root, paths, None, budget, root_identity, options)
}

/// [`hash_files_cached`] for a caller that already holds each file's stat
/// from a rooted walk (`stamps[i]` belongs to `paths[i]`): a `Some` stamp is
/// used as the pre-read metadata observation, and a `None` (or absent
/// `stamps`) observes by path. Stamps NEVER skip content reads. A historical
/// row is only learned when a stat AFTER the read equals this observation.
pub fn hash_files_cached_stamped<D>(
    root_path: &Path,
    root: &checkpoint_fs::RootedDir<D>,
    paths: &[String],
    stamps: Option<&[Option<StatStamp>]>,
    budget: checkpoint_fs::ByteBudget,
    root_identity: &str,
    options: Option<&StatCacheOptions>,
) -> Vec<HashOutcome>
where
    D: checkpoint_fs::backend::DirHandle + Sync,
{
    debug_assert!(stamps.is_none_or(|s| s.len() == paths.len()));
    let old = options.map(|options| StatCache::load(options, root_identity));
    let caching = options.is_some();
    let stamp_of = |rel: &str| probe_stamp(root_path, rel);
    let rows: Vec<(HashOutcome, Option<Learned>)> =
        run_ordered(paths, default_threads(), |index, rel: &String| {
            let before = if caching {
                match stamps.and_then(|s| s[index]) {
                    Some(walked) => Some(walked),
                    None => stamp_of(rel),
                }
            } else {
                None
            };
            let read_at = now_ns();
            match root.hash_file_streaming(rel, budget) {
                Ok(Some((outcome, hex))) => {
                    let learned = before
                        .filter(|b| b.size == outcome.bytes && stamp_of(rel).as_ref() == Some(b))
                        .and_then(|b| Learned::new(b, read_at, &hex));
                    (Ok(Some(hex)), learned)
                }
                Ok(None) => (Ok(None), None),
                Err(error) => (Err(error), None),
            }
        });
    let mut out = Vec::with_capacity(rows.len());
    if let Some(old) = &old {
        let mut next = StatCache::empty(old.racy_margin());
        let mut dirty = false;
        for (rel, (outcome, learn)) in paths.iter().zip(rows) {
            if let Some(learned) = learn {
                dirty |= next.remember_verified(rel, learned, Some(old));
            }
            out.push(outcome);
        }
        if let Some(options) = options {
            if dirty || next.len() != old.len() {
                let _ = next.store(options, root_identity);
            }
        }
    } else {
        out.extend(rows.into_iter().map(|(outcome, _)| outcome));
    }
    out
}
