//! Which policy a resumed reclaim judges the tree in the trash area by.

use super::*;
use crate::policy::{PolicySource, AUTO_SOURCE};
use checkpoint_capture::IgnoreSet;

impl Run<'_> {
    /// The policy for checking the tree in the trash area: the one this run
    /// began with, or, for a resumed run, the one resolved now, which must be
    /// the one recorded when the reclaim began. Detected build output that a
    /// quarantine has begun to free is the one exception ([`Self::freed_auto`]).
    pub(super) fn trash_policy(&self, tree: &Path) -> Result<ResolvedPolicy, CheckpointError> {
        if let Some(policy) = &self.policy {
            return Ok(policy.clone());
        }
        let policy = policy::resolve(tree, &self.store)?;
        if let Some(freed) = self.freed_auto(&policy)? {
            return Ok(freed);
        }
        if policy.hash != self.record.policy_hash {
            let trash = self
                .record
                .reclaim
                .as_ref()
                .map_or("", |info| info.trash_path.as_str());
            let began = self
                .record
                .policy_hash
                .as_deref()
                .map_or("no policy".to_string(), |h| format!("sha256 {h}"));
            return Err(refusal(
                "ws/policy-changed",
                format!(
                    "the ignore policy changed since this reclaim of {} began ({}), so the rescue cannot be verified against what was shown; nothing more was deleted",
                    self.record.name,
                    policy.describe()
                ),
                JsonObject::from([(
                    "recover",
                    JsonValue::from(format!(
                        "put back the .ckptignore or build output it began under ({began}) and run the same command again; or abandon this attempt with {} and run {} to plan afresh under the policy now in force",
                        self.way_back(trash),
                        advice::named_command(&self.store, advice::selector(&self.record), "--dry-run")
                    )),
                )]),
            ));
        }
        Ok(policy)
    }

    /// A stale reclaim under an auto-detected policy that has begun to free
    /// the detected output. Detecting again would find the output, and the
    /// fingerprints that made it output, gone; so the policy is the one the
    /// rescue was made under, read back from it and checked against the
    /// record. While the free is under way (a quarantine resumed after a
    /// crash in it) the recorded roots stay ignored, so that it can finish.
    /// Once it is done (quarantined, purging) nothing is ignored at all: the
    /// rescue holds everything that was not output, so a tree that matches
    /// it under no policy holds nothing new, under the roots that were output
    /// included, and anything there now is held, never deleted unsaved.
    ///
    /// A `.ckptignore` that appeared since is a changed policy, refused as
    /// ever: `None` here, then the hash comparison.
    fn freed_auto(&self, now: &ResolvedPolicy) -> Result<Option<ResolvedPolicy>, CheckpointError> {
        if matches!(now.source, PolicySource::Tree | PolicySource::Project) {
            return Ok(None);
        }
        let Some(info) = self.current().reclaim.filter(|info| info.op == self.op) else {
            return Ok(None);
        };
        let done = info.due_at.is_some() && info.phase != PHASE_INTENT;
        if !(done || info.freeing_started) || info.ignore_digest.is_none() {
            return Ok(None);
        }
        let Some(tip) = info.rescue_checkpoint.as_deref() else {
            return Ok(None);
        };
        let rescued = self.rescue_policy(tip)?;
        let recorded = policy::auto_hash(rescued.ignore.patterns());
        if rescued.ignore.source() != Some(AUTO_SOURCE)
            || self.record.policy_hash.as_deref() != Some(recorded.as_str())
        {
            return Ok(None);
        }
        let ignore = if done {
            IgnoreSet::explicit(Some(AUTO_SOURCE.to_string()), Vec::new())
        } else {
            rescued.ignore
        };
        Ok(Some(ResolvedPolicy::read_back(
            ignore,
            self.record.policy_hash.clone(),
        )))
    }

    /// Recorded immediately before a quarantine frees the ignored output, so
    /// that a run resuming after a crash in the free knows it began.
    pub(super) fn freeing_begins(&self) -> Result<(), CheckpointError> {
        self.registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                match r.reclaim.as_mut().filter(|info| info.op == self.op) {
                    Some(info) => {
                        info.freeing_started = true;
                        Ok(())
                    }
                    None => Err(refusal(
                        "ws/busy",
                        "the reclaim record changed under this run",
                        JsonObject::new(),
                    )),
                }
            })
            .map(drop)
    }
}
