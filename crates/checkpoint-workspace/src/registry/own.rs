//! `ws new`'s own writes to its `creating` record, under the run's workspace
//! lock instead of the store lock.

use super::*;

impl Registry {
    /// Read-modify-write the `creating` record of the `ws new` operation
    /// `op`, for the run that holds the workspace's own lock
    /// ([`Self::create_lock`]) from its intent to its end, WITHOUT the store
    /// lock. Only such a run writes a `creating` record of `ws new` (every
    /// other verb refuses one and writes nothing to it; `--continue` and
    /// `--abandon` take the same lock), so that lock is the record's
    /// cross-process exclusion; readers take no lock, and the write is one
    /// rename. `f` may refuse; nothing is written then. A record that is not
    /// `creating` with this `op` refuses `ws/busy`.
    ///
    /// Durability is the caller's choice per write (the write-ahead rule):
    /// a `barrier` syncs the staged file and the directory, so this version
    /// survives a power loss and may guard an effect outside the store that
    /// follows it; otherwise only the staged file is synced, so a power loss
    /// leaves this version or the previous one, each whole (never a torn or
    /// empty record), and the run falls back to that earlier phase.
    pub(crate) fn update_own_creating<T>(
        &self,
        authority: &PlatformRootedDir,
        workspace_id: &str,
        op: &str,
        barrier: bool,
        f: impl FnOnce(&mut Record) -> Result<T, CheckpointError>,
    ) -> Result<(Record, T), CheckpointError> {
        authority.assert_path_binding(&self.store)?;
        let rel = Self::rel(workspace_id);
        let gone = || {
            refusal(
                "ws/no-such-workspace",
                format!("workspace {workspace_id} is no longer registered"),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        };
        let bytes = authority
            .read_file_bounded(&rel, RECORD_BUDGET)?
            .ok_or_else(gone)?;
        let mut record = parse_json_bytes(&bytes)
            .map_err(|e| e.message)
            .and_then(|v| Record::from_json(&v))
            .map_err(|why| {
                refusal(
                    "ws/busy",
                    format!("the ws new record {rel} cannot be read ({why})"),
                    detail([("workspace_id", JsonValue::from(workspace_id))]),
                )
            })?;
        if record.workspace_id != workspace_id
            || record.state != STATE_CREATING
            || record.create.as_ref().map(|c| c.op.as_str()) != Some(op)
        {
            return Err(refusal(
                "ws/busy",
                "the ws new record changed under this run",
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            ));
        }
        let value = f(&mut record)?;
        if barrier {
            self.write_record(authority, &record)?;
        } else {
            let mut bytes = canonical_bytes(&record.to_json())?;
            bytes.push(b'\n');
            authority
                .stage_publication(REGISTRY_DIR, "write", &bytes, PublishOptions::DURABLE)?
                .promote(
                    REGISTRY_DIR,
                    &format!("{workspace_id}.json"),
                    PublishOptions::ATOMIC_ONLY,
                )?;
        }
        Ok((record, value))
    }
}
