//! Which policy a resumed reclaim judges the tree in the trash area by.

use super::*;
use crate::policy::{PolicySource, AUTO_SOURCE};
use checkpoint_capture::IgnoreSet;

impl Run<'_> {
    /// The ONE answer to "what does this run judge the tree in the trash
    /// area by", for every step that verifies, saves or deletes it: the
    /// quarantine and its resume, the purge (`purging`), the history checks
    /// and the last look, and the settling of a delete already under way
    /// (`deleting`, given the rescue it was recorded against).
    ///
    /// - A stale reclaim under detected build output that has begun to free
    ///   that output is judged by [`Self::freed_auto`], whichever step asks,
    ///   a delete under way included.
    /// - Otherwise a delete under way judges by the policy its rescue was
    ///   made under, read back from the rescue (the tree's own `.ckptignore`
    ///   may already be deleted).
    /// - Otherwise: the policy this run began with, or, for a resumed run,
    ///   the one resolved now, which must be the one recorded when the
    ///   reclaim began.
    pub(super) fn trash_policy(
        &self,
        tree: &Path,
        deleting: Option<&str>,
    ) -> Result<ResolvedPolicy, CheckpointError> {
        if let Some(recorded) = deleting {
            return match self.freed_auto()? {
                Some(freed) => Ok(freed),
                None => self.rescue_policy(recorded),
            };
        }
        if let Some(policy) = &self.policy {
            return Ok(policy.clone());
        }
        let policy = policy::resolve(tree, &self.store)?;
        // A `.ckptignore` that appeared since is a changed policy, refused
        // as ever (its hash is never an auto policy's).
        if !matches!(policy.source, PolicySource::Tree | PolicySource::Project) {
            if let Some(freed) = self.freed_auto()? {
                return Ok(freed);
            }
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
                .map_or("no policy".to_string(), |h| {
                    if h.starts_with(policy::AUTO_HASH_PREFIX) {
                        h.to_string()
                    } else {
                        format!("sha256 {h}")
                    }
                });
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
    /// FIRST rescue was made under, read back from it and checked against
    /// the record. While the free is under way (a quarantine resumed after a
    /// crash in it) the recorded roots stay ignored, so that it can finish.
    /// Once it is done (quarantined, purging, deleting) nothing is ignored
    /// at all: the rescue holds everything that was not output, so a tree
    /// that matches it under no policy holds nothing new, under the roots
    /// that were output included, and anything there now is held by a purge
    /// or saved by a delete under way, never deleted unsaved.
    ///
    /// The first rescue, not the latest: a delete under way that saved what
    /// appeared saved it under no policy, as a second checkpoint.
    fn freed_auto(&self) -> Result<Option<ResolvedPolicy>, CheckpointError> {
        let Some(info) = self.current().reclaim.filter(|info| info.op == self.op) else {
            return Ok(None);
        };
        let done = info.due_at.is_some() && info.phase != PHASE_INTENT;
        if !(done || info.freeing_started) || info.ignore_digest.is_none() {
            return Ok(None);
        }
        let Some(first) = info
            .rescue_checkpoints
            .first()
            .or(info.rescue_checkpoint.as_ref())
        else {
            return Ok(None);
        };
        let rescued = self.rescue_policy(first)?;
        if rescued.ignore.source() != Some(AUTO_SOURCE) {
            return Ok(None);
        }
        let recorded = policy::auto_hash(rescued.ignore.patterns());
        if self.record.policy_hash.as_deref() != Some(recorded.as_str()) {
            return Err(refusal(
                "ws/cannot-tell",
                format!(
                    "the rescue of {} was made under detected build output, but not the \
                     output its record says it began under, so what may be deleted cannot \
                     be decided; nothing more was deleted",
                    self.record.name
                ),
                JsonObject::new(),
            ));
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
