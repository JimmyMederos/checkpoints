//! What `ws reclaim --stale` says and asks on Windows only. Every function here
//! does nothing on the other platforms.

use std::path::Path;
use std::time::SystemTime;

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_workspace::activity::journal;
use checkpoint_workspace::reclaim::{self, ReclaimReport};
use checkpoint_workspace::registry::Registry;

use super::{count, iso, Judged, Reason};
use crate::args::ParsedArgs;

/// `--sudo-scan` is taken, so that one command line serves every system, and
/// said to do nothing.
pub(super) fn note_sudo_scan(parsed: &ParsedArgs, doc: &mut JsonValue, lines: &mut Vec<String>) {
    if !cfg!(windows) || !parsed.flag_bool("sudo-scan") {
        return;
    }
    let note = "--sudo-scan does nothing on Windows: the programs that use a workspace are found \
                without it, whoever runs them";
    if let JsonValue::Object(doc) = doc {
        doc.set("note", JsonValue::from(note));
    }
    lines.push(note.to_string());
}

/// The time a tree's age is measured at: after the look at it, or what changed
/// while the others were looked at is "in the future". Elsewhere the time the
/// run began, as it has always been.
pub(super) fn after_the_look(began: SystemTime) -> SystemTime {
    if cfg!(windows) {
        SystemTime::now()
    } else {
        began
    }
}

/// Write down how far the change journal of every volume with a workspace is,
/// so that a later run can show how long a tree was left alone.
pub(super) fn note_journals(registry: &Registry, judged: &[Judged]) {
    let mut volumes = Vec::new();
    for j in judged {
        let volume = j.activity.as_ref().and_then(|seen| seen.volume);
        if volume.is_some() && !volumes.contains(&volume) {
            volumes.push(volume);
            journal::note(registry, Path::new(&j.record.path));
        }
    }
}

/// Which programs use the tree. Each entry of the tree is asked, which takes
/// much longer than everything before it, so only when nothing but a missing
/// release already says no.
pub(super) fn look_for_programs(judged: &mut Judged) {
    let decided = judged
        .reasons
        .iter()
        .any(|reason| reason.code != "stale/not-released");
    if !cfg!(windows) || decided {
        return;
    }
    if let Some(blocker) = reclaim::who_uses(Path::new(&judged.record.path)) {
        judged.reasons.push(Reason {
            code: if blocker.cannot_tell {
                "stale/use-unknown"
            } else {
                "stale/in-use"
            },
            message: blocker.message,
            cannot_tell: blocker.cannot_tell,
        });
        judged.in_use = blocker.in_use;
    }
}

/// The row's `holders`, `unanswered` and `quiet_since`.
pub(super) fn describe(judged: &Judged, row: &mut JsonObject) {
    if !cfg!(windows) {
        return;
    }
    let in_use = judged.in_use.as_deref().cloned().unwrap_or_default();
    in_use.describe_into(row);
    let quiet = judged.activity.as_ref().and_then(|a| a.quiet.as_ref());
    row.set(
        "quiet_since",
        quiet
            .and_then(|quiet| quiet.since)
            .map_or(JsonValue::Null, |at| JsonValue::from(iso(at))),
    );
}

/// The programs a refusal names and the way out it gives, in the row of its
/// action; the way out again, for the line.
pub(super) fn refused(refusal: &CheckpointError, row: &mut JsonObject) -> String {
    if !cfg!(windows) {
        return String::new();
    }
    for key in ["holders", "unanswered", "recover"] {
        if let Some(named) = refusal.detail.get(key) {
            row.set(key, named.clone());
        }
    }
    let recover = refusal.detail.get("recover").and_then(JsonValue::as_str);
    recover.map_or(String::new(), |way| format!(". To go on: {way}"))
}

/// How many entries went with named data streams, over every run; the words
/// for the line, when there were any.
pub(super) fn streams_deleted(report: &ReclaimReport, row: &mut JsonObject) -> String {
    let info = report.record.reclaim.as_ref();
    let Some(streams) = info.and_then(|info| info.streams.as_ref()) else {
        return String::new();
    };
    row.set("named_streams_deleted", count(streams.deleted));
    row.set(
        "named_streams_deleted_at_least",
        JsonValue::Bool(streams.at_least),
    );
    if (streams.deleted, streams.at_least) == (0, false) {
        return String::new();
    }
    streams
        .sentence()
        .map_or(String::new(), |said| format!("; {said}"))
}
