//! The times of what a recycle writes (H154). A build tool takes a source that
//! is not later than its output for unchanged. So, before the index has their
//! times: every file of the commit that ckpt wrote, in this run or in one that
//! stopped, is later than all the build output there is. A file that stays in
//! the tree keeps its time.
//!
//! The output is asked about right after the last look at who uses the tree: a
//! build can have ended after the files were staged, or have run in the tree of
//! a recycle that stopped. Elsewhere than on Windows nothing is asked: what was
//! written until then is not later than now.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;

/// When a placed file says it was written.
#[derive(Debug, Clone, Copy)]
pub(super) struct PlacingTime {
    /// A file that was written before this can be older than the build output.
    pub after: SystemTime,
    /// What such a one gets instead. Not before `after`.
    pub at: SystemTime,
}

/// Nanoseconds since 1970, as [`StagedId`] has them.
fn ns(at: SystemTime) -> i128 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    }
}

impl Run<'_> {
    /// Find out when what is placed has to be written.
    pub(super) fn time_the_placing(&mut self) -> Result<(), CheckpointError> {
        let t = Instant::now();
        #[cfg(windows)]
        let time = self.time_to_place()?;
        #[cfg(not(windows))]
        let time = {
            let now = SystemTime::now();
            PlacingTime {
                after: now,
                at: now,
            }
        };
        self.time = Some(time);
        self.timings.push(("times", ms(t)));
        Ok(())
    }

    /// The file at `rel` in `dir`, just seen to be `want` and nobody else's, as
    /// `id`: give it a later time if it needs one. Returns what it is known by
    /// then.
    pub(super) fn freshen(
        &self,
        dir: &PlatformRootedDir,
        rel: &str,
        want: &ManifestEntry,
        id: StagedId,
    ) -> Result<StagedId, CheckpointError> {
        let Some(time) = self.time else {
            return Ok(id);
        };
        if !matches!(want, ManifestEntry::File { .. }) || id.1 >= ns(time.after) {
            return Ok(id);
        }
        let cannot = |why: String| {
            fail(
                "ws/recycle-staging",
                format!("the time of {rel} could not be set: {why}"),
            )
        };
        // Windows sets it only through a handle that may write.
        #[cfg(windows)]
        let file = dir.open_regular_file_write(rel);
        #[cfg(not(windows))]
        let file = dir.open_regular_file(rel);
        let file = file
            .map_err(|err| cannot(err.message))?
            .ok_or_else(|| cannot("it is gone".to_string()))?;
        let is = |id: StagedId| -> Result<bool, CheckpointError> {
            Ok(stat_at(dir, rel)?.is_some_and(|(_, now)| now == id))
        };
        if !is(id)? {
            return Err(cannot("it was changed just now".to_string()));
        }
        file.set_modified(time.at)
            .map_err(|err| cannot(err.to_string()))?;
        drop(file);
        match stat_at(dir, rel)? {
            Some((_, now)) if now.0 == id.0 => Ok(now),
            _ => Err(cannot("it was changed just now".to_string())),
        }
    }

    /// [`Self::freshen`] every file that a run which stopped has placed in the
    /// tree. (`need`: what this one places.)
    pub(super) fn freshen_placed(
        &self,
        tree: &PlatformRootedDir,
        need: &[ManifestEntry],
    ) -> Result<(), CheckpointError> {
        let Some(time) = self.time.filter(|_| self.proof.is_none()) else {
            return Ok(()); // This run cleared the tree, so nothing was placed yet.
        };
        let need: HashSet<&str> = need.iter().map(ManifestEntry::path).collect();
        let tip = self.info().rescue_tip().unwrap_or_default();
        let rescued =
            crate::saved::load_manifest(&StoreReader::new(&self.store), tip).map_err(|why| {
                fail(
                    "ws/rescue-unverified",
                    format!("the rescue's manifest could not be read: {why}"),
                )
            })?;
        let rescued: HashMap<&str, &ManifestEntry> = {
            let entries = rescued.entries().iter();
            entries.map(|entry| (entry.path(), entry)).collect()
        };
        let began = checkpoint_format::parse_iso_ms_utc(&self.info().started_at)
            .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms.try_into().ok()?)));
        for entry in self.checkout.entries() {
            let path = entry.path();
            if need.contains(path) {
                continue;
            }
            let Some((_, id)) = stat_at(tree, path)? else {
                continue;
            };
            // One that was there before stays as it is. (It was written anew if
            // it had another name outside, and then since the recycle began.)
            let was_there = rescued.get(path).is_some_and(|old| same_entry(old, entry))
                && began.is_none_or(|began| id.1 < ns(began));
            if was_there || id.1 >= ns(time.after) {
                continue;
            }
            // What somebody changed meanwhile is not touched: [`Self::verify`]
            // finds it.
            if let Some(id) = Self::staged_is(tree, path, entry) {
                self.freshen(tree, path, entry, id)?;
            }
        }
        Ok(())
    }
}
