//! PREFLIGHT (Windows): ask the OS, before the first effect, whether the files
//! a restore must delete or overwrite can be.
//!
//! Windows refuses to delete or replace a file whose read-only attribute is
//! set, and one another program holds open without `FILE_SHARE_DELETE`. Found
//! only at the moment of the delete or the replace, either one stops the
//! restore part way: some files already switched, an interrupted restore on
//! record, the store blocked (docs/HAZARDS.md W4; PR #3 review, F1). Both are
//! facts the OS can state in advance, so the plan is refused up front, naming
//! the files, and nothing has changed.
//!
//! Read-only is stable until someone clears it. Held-open is not: a program can
//! open a file a moment after this ran. So the check runs three times, each a
//! cheap open-and-close that changes nothing: by the dry run, by the real run
//! before it asks for consent, and once more right after the rescue (which can
//! take long) and BEFORE the intent is recorded, so a file that became held
//! during the rescue still stops the restore with no record of an interruption.
//! What can still happen is a holder arriving between that last check and the
//! file's own delete: then the restore stops as before and the interrupted
//! restore is recorded and explained (`interrupted_restore_advice`).
//!
//! On Linux (and any backend with nothing to say) every probe answers `None`
//! and this module does nothing.

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::ReplaceProbe;

use super::refuse;
use crate::announce::Announcement;
use crate::LiveTreeAuthority;

/// One file that cannot be deleted or replaced now, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockedFile {
    pub path: String,
    pub why: ReplaceProbe,
}

/// Ask the OS about every file the announcement says will be deleted or
/// overwritten. An entry that is gone or that this platform has no question
/// about is not blocked.
pub(crate) fn blocked_files(
    authority: &LiveTreeAuthority,
    announcement: &Announcement,
) -> Result<Vec<BlockedFile>, CheckpointError> {
    let mut paths: Vec<&str> = announcement
        .deletes
        .iter()
        .filter(|row| !row.is_link)
        .map(|row| row.path.as_str())
        .chain(
            announcement
                .overwrites
                .iter()
                .filter(|row| !row.is_link)
                .map(|row| row.path.as_str()),
        )
        .collect();
    paths.sort_unstable();
    paths.dedup();
    let mut blocked = Vec::new();
    for path in paths {
        match authority.rooted().probe_replace(path)? {
            None | Some(ReplaceProbe::Free) => {}
            Some(why) => blocked.push(BlockedFile {
                path: path.to_string(),
                why,
            }),
        }
    }
    Ok(blocked)
}

/// Refuse when any file the restore must replace or delete cannot be. Nothing
/// has changed when this returns an error.
pub(crate) fn refuse_if_blocked(
    authority: &LiveTreeAuthority,
    announcement: &Announcement,
) -> Result<(), CheckpointError> {
    let blocked = blocked_files(authority, announcement)?;
    if blocked.is_empty() {
        Ok(())
    } else {
        Err(blocked_refusal(&blocked))
    }
}

fn why_text(why: ReplaceProbe) -> &'static str {
    match why {
        ReplaceProbe::ReadOnly => "read-only: clear the attribute with `attrib -R` on it",
        ReplaceProbe::HeldOpen => {
            "held open by another program that does not allow it to be replaced: close that program"
        }
        ReplaceProbe::Denied => "Windows denies replacing or deleting it (check its permissions)",
        ReplaceProbe::Free => "free",
    }
}

fn why_code(why: ReplaceProbe) -> &'static str {
    match why {
        ReplaceProbe::ReadOnly => "read-only",
        ReplaceProbe::HeldOpen => "held-open",
        ReplaceProbe::Denied => "denied",
        ReplaceProbe::Free => "free",
    }
}

/// The refusal, pure so it is tested on every platform. Names every file and
/// what to do about each; the restore has not started.
pub(crate) fn blocked_refusal(blocked: &[BlockedFile]) -> CheckpointError {
    const SHOWN: usize = 20;
    let mut lines: Vec<String> = blocked
        .iter()
        .take(SHOWN)
        .map(|file| format!("  {}  ({})", file.path.escape_debug(), why_text(file.why)))
        .collect();
    if blocked.len() > SHOWN {
        lines.push(format!(
            "  ...and {} more (all are in --json)",
            blocked.len() - SHOWN
        ));
    }
    let rows: Vec<JsonValue> = blocked
        .iter()
        .map(|file| {
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(file.path.as_str())),
                ("why", JsonValue::from(why_code(file.why))),
            ]))
        })
        .collect();
    refuse(
        "restore/files-blocked",
        format!(
            "{} file(s) this restore must replace or delete cannot be changed right now, so \
             nothing was changed:\n{}\nfix these and run the restore again. ckpt does not clear \
             attributes or close programs for you. A program can still open a file after this \
             check; if that happens the restore stops part way and the refusal then says how to \
             go on",
            blocked.len(),
            lines.join("\n"),
        ),
        JsonObject::from([("files", JsonValue::Array(rows))]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refusal_names_every_file_and_what_to_do_and_changes_nothing() {
        let blocked = vec![
            BlockedFile {
                path: "a/ro.txt".into(),
                why: ReplaceProbe::ReadOnly,
            },
            BlockedFile {
                path: "held.txt".into(),
                why: ReplaceProbe::HeldOpen,
            },
        ];
        let error = blocked_refusal(&blocked);
        assert_eq!(error.code, "restore/files-blocked");
        assert!(error.message.contains("a/ro.txt"), "{}", error.message);
        assert!(error.message.contains("attrib -R"), "{}", error.message);
        assert!(error.message.contains("held.txt"), "{}", error.message);
        assert!(
            error.message.contains("close that program"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("nothing was changed"),
            "{}",
            error.message
        );
        let rows = error
            .detail
            .get("files")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn a_long_list_is_cut_in_the_text_and_whole_in_the_detail() {
        let blocked: Vec<BlockedFile> = (0..25)
            .map(|i| BlockedFile {
                path: format!("f{i:02}.txt"),
                why: ReplaceProbe::ReadOnly,
            })
            .collect();
        let error = blocked_refusal(&blocked);
        assert!(error.message.contains("and 5 more"), "{}", error.message);
        assert!(!error.message.contains("f24.txt"));
        let rows = error
            .detail
            .get("files")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert_eq!(rows.len(), 25);
    }
}
