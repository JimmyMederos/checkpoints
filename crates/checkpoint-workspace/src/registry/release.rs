//! Registry updates for explicit workspace release and undo.

use super::*;

impl Registry {
    /// Mark a ready workspace released (`released`) or in use again, under
    /// the store lock. Only a `ready` record can change: a reclaim in
    /// progress or done owns the record's lifecycle. Releasing twice keeps
    /// the first time.
    pub fn set_released(
        &self,
        workspace_id: &str,
        released: bool,
    ) -> Result<Record, CheckpointError> {
        self.set_released_clearing(workspace_id, released, None)
            .map(|(record, _)| record)
    }

    /// [`Self::set_released`] that, in the same update, also clears the
    /// session in `clear` when it is still the record's: one the caller
    /// showed to be over (ended, or, on the person's word, from an earlier
    /// boot of this machine). A refusal changes nothing, the session
    /// included. Returns the record and whether the session was cleared.
    pub fn set_released_clearing(
        &self,
        workspace_id: &str,
        released: bool,
        clear: Option<&str>,
    ) -> Result<(Record, bool), CheckpointError> {
        let (record, cleared) = self.update("ws release", workspace_id, |record| {
            if record.state != STATE_READY {
                let mut details = detail([
                    ("workspace_id", JsonValue::from(record.workspace_id.as_str())),
                    ("state", JsonValue::from(record.state.as_str())),
                ]);
                if cfg!(target_os = "macos") {
                    use checkpoint_reconcile::restore_command::{render, with_recovery_store};
                    let hint = with_recovery_store(&self.store, || {
                        render("ws list", None, None, &["--json"], Default::default())
                            .describe(|code| format!("Inspect the registry with {code}."))
                    });
                    details.set("hint", JsonValue::from(hint));
                }
                return Err(refusal(
                    "ws/not-ready",
                    format!(
                        "workspace {} is {}, not ready: only a ready workspace can be released or taken back{}",
                        record.name,
                        record.state,
                        crate::reclaim::advice::and_if_removed(&self.store, record)
                    ),
                    details,
                ));
            }
            // The Git admin path needs a rooted unlink before macOS can use it.
            #[cfg(not(target_os = "macos"))]
            let _ = crate::restore::git::clear_own_ready_lock(record);
            let cleared = clear.is_some_and(|unit| {
                record.session.as_ref().is_some_and(|s| s.unit == unit)
            });
            if cleared {
                record.session = None;
            }
            if !released {
                record.released_at = None;
            } else if record.released_at.is_none() {
                record.released_at = Some(now_iso());
            }
            // A running session's end follows the latest word: kept after
            // `--undo`, a release again after `ws release`.
            if let Some(session) = record.session.as_mut() {
                session.keep = !released;
            }
            Ok(cleared)
        })?;
        // From here on the tree is to be left alone, and a stale reclaim must
        // be able to show that it was (Windows).
        if released {
            crate::activity::journal::note(self, Path::new(&record.path));
        }
        Ok((record, cleared))
    }
}
