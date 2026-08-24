//! Describe walkers + the durable restore-intent record (Wave 1 completion).
//!
//! Pure functions over RESOLUTION OUTPUTS: the Wave-2 executor resolves
//! every planned row immediately-before-touch (resolve.rs/write.rs) and
//! these turn those verdicts into the ceremony's measured consequence and
//! the crash-recovery record.

use super::announce::{Announcement, DeleteRow};
use super::resolve::UnlinkResolution;
use super::write::WriteResolution;

/// Walk the unlink resolutions into a measured announcement. Non-ok rows
/// are NOT counted — a size that could not be measured cannot be promised
/// as destroyed.
pub fn describe_delete_set(
    root: &str,
    rows: &[(String, UnlinkResolution)],
) -> (Announcement, Vec<(String, String)>) {
    let mut announcement = Announcement {
        root: root.to_string(),
        deletes: vec![],
        overwrites: vec![],
    };
    let mut blocked = vec![];
    for (path, resolution) in rows {
        match resolution {
            UnlinkResolution::Ok { size, is_link, .. } => announcement.deletes.push(DeleteRow {
                path: path.clone(),
                size: *size,
                is_link: *is_link,
            }),
            other => blocked.push((
                path.clone(),
                match other {
                    UnlinkResolution::Gone => "gone".to_string(),
                    UnlinkResolution::Escaped { .. } => "escaped".to_string(),
                    UnlinkResolution::Protected { boundary, .. } => {
                        format!("protected:{boundary}")
                    }
                    UnlinkResolution::Directory { .. } => "directory".to_string(),
                    UnlinkResolution::Ok { .. } => unreachable!(),
                },
            )),
        }
    }
    (announcement, blocked)
}

/// Walk the write resolutions into overwrite rows (bytes_at_risk from the
/// CURRENT file's lstat where one exists).
pub fn describe_write_set(
    authority: &crate::LiveTreeAuthority,
    writes: &[(String, WriteResolution)],
) -> (Vec<super::announce::OverwriteRow>, Vec<(String, String)>) {
    use super::announce::OverwriteRow;
    let mut overwrites = vec![];
    let mut blocked = vec![];
    for (path, resolution) in writes {
        if let WriteResolution::Ok { resolved, .. } = resolution {
            match std::fs::symlink_metadata(resolved) {
                Ok(meta) => overwrites.push(OverwriteRow {
                    path: path.clone(),
                    bytes_at_risk: meta.len(),
                    new_size: 0,
                    is_link: meta.file_type().is_symlink(),
                }),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {} // fresh create
                Err(err) => blocked.push((path.clone(), err.to_string())),
            }
        } else {
            blocked.push((path.clone(), "unresolved".to_string()));
        }
    }
    let _ = authority;
    (overwrites, blocked)
}

/// THE DURABLE RESTORE INTENT (`files-restore.mjs:48`): recorded BEFORE
/// execution, updated per phase, read back by inspection/resume.
pub const RESTORE_INTENT_FILE: &str = "restore-intent.json";

/// Record an intent phase durably in the control directory (staging +
/// rename through the rooted authority — the same law as every persisted
/// write). `record` must be valid JSON.
pub fn record_intent(
    control_dir: &std::path::Path,
    record: &checkpoint_format::JsonValue,
) -> std::io::Result<()> {
    // JS parity (files-restore.mjs durableWriteText call site): the control
    // directory is created RECURSIVELY, and intent bytes are TWO-SPACE JSON
    // with a trailing newline — observable evidence, not canonical identity
    // bytes, so it renders like the frozen engine's.
    std::fs::create_dir_all(control_dir)?;
    let rooted = checkpoint_fs::PlatformRootedDir::open(control_dir)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let text = format!("{}\n", render_two_space(record, 0));
    use checkpoint_fs::PublishOptions;
    rooted
        .durable_write(
            RESTORE_INTENT_FILE,
            text.as_bytes(),
            PublishOptions::DURABLE,
        )
        .map(|_| ())
        .map_err(|e| std::io::Error::other(e.to_string()))
}

/// Two-space JSON rendering (JS JSON.stringify(value, null, 2) shape).
fn render_two_space(value: &checkpoint_format::JsonValue, indent: usize) -> String {
    use checkpoint_format::JsonValue;
    let pad = "  ".repeat(indent);
    let inner = "  ".repeat(indent + 1);
    match value {
        JsonValue::Object(o) => {
            let rows: Vec<String> = o
                .iter()
                .map(|(k, v)| {
                    let key =
                        checkpoint_format::stringify_json(&JsonValue::from(k.to_string())).unwrap();
                    format!("{inner}{key}: {}", render_two_space(v, indent + 1))
                })
                .collect();
            format!("{{\n{}\n{pad}}}", rows.join(",\n"))
        }
        JsonValue::Array(a) => {
            let rows: Vec<String> = a
                .iter()
                .map(|v| format!("{inner}{}", render_two_space(v, indent + 1)))
                .collect();
            format!("[\n{}\n{pad}]", rows.join(",\n"))
        }
        other => checkpoint_format::stringify_json(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Read the last recorded intent, if any.
pub fn inspect_intent(
    control_dir: &std::path::Path,
) -> std::io::Result<Option<checkpoint_format::JsonValue>> {
    let rooted = checkpoint_fs::PlatformRootedDir::open(control_dir)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    match rooted.read_file_bounded(
        RESTORE_INTENT_FILE,
        checkpoint_fs::budget::ByteBudget::RESTORE_INTENT,
    ) {
        Ok(Some(bytes)) => Ok(Some(
            checkpoint_format::parse_json(&String::from_utf8_lossy(&bytes))
                .map_err(|e| std::io::Error::other(e.to_string()))?,
        )),
        Ok(None) => Ok(None),
        Err(e) => Err(std::io::Error::other(e.to_string())),
    }
}
