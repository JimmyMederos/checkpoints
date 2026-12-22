//! Who uses the tree: a tree in use, or one where that cannot be told, is never
//! recycled.

use super::*;

/// [`holders_check`] right before the tree is changed, when every handle of
/// this run's own in it is closed.
pub(super) fn last_holders_check(tree: &Path, sudo_scan: bool) -> Result<(), CheckpointError> {
    #[cfg(windows)]
    {
        let _ = sudo_scan;
        windows::holders_check(tree, true, true)
    }
    #[cfg(not(windows))]
    holders_check(tree, sudo_scan)
}

/// Refuse a tree any process of the user holds, or one where that cannot
/// be told (unless `--sudo-scan` reads the processes the scan could not).
#[cfg(not(windows))]
pub(super) fn holders_check(tree: &Path, sudo_scan: bool) -> Result<(), CheckpointError> {
    let (seen, asked) = crate::activity::holders(tree, sudo_scan);
    if let Err(why) = asked {
        // `why` names the helper's problem and `ckpt ws setup-holder-scan`.
        return Err(refusal(
            "ws/cannot-tell",
            format!(
                "--sudo-scan failed: {why}; whether any of {} of your processes ({}) uses \
                 {} cannot be told",
                seen.unreadable_processes.len(),
                crate::activity::name_processes(&seen.unreadable_processes),
                tree.display()
            ),
            uninspectable_detail(&seen.unreadable_processes),
        ));
    }
    if let Some(holder) = seen.holders.first() {
        return Err(refusal(
            "ws/recycle-in-use",
            format!(
                "{} (pid {}) is using {} ({} {}): a tree in use is never recycled",
                if holder.command.is_empty() {
                    "a process"
                } else {
                    &holder.command
                },
                holder.pid,
                tree.display(),
                holder.how,
                holder.path
            ),
            JsonObject::from([("pid", JsonValue::Int(i64::from(holder.pid)))]),
        ));
    }
    if !seen.process_scan || !seen.unreadable_processes.is_empty() {
        if seen.unreadable_processes.is_empty() {
            return Err(fail(
                "ws/cannot-tell",
                format!(
                    "whether any process uses {} cannot be told: the processes could not be \
                     listed (no /proc)",
                    tree.display()
                ),
            ));
        }
        return Err(refusal(
            "ws/cannot-tell",
            format!(
                "whether any process uses {} cannot be told ({} of your processes cannot be \
                 inspected without privilege: {}). {}",
                tree.display(),
                seen.unreadable_processes.len(),
                crate::activity::name_processes(&seen.unreadable_processes),
                crate::activity::uninspectable_advice(if sudo_scan {
                    SudoScan::Ran
                } else {
                    SudoScan::Off
                })
            ),
            uninspectable_detail(&seen.unreadable_processes),
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn uninspectable_detail(processes: &[(u32, String)]) -> JsonObject {
    JsonObject::from([(UNINSPECTABLE, uninspectable_json(processes))])
}
