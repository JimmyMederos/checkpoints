//! THE LAST LOOK: what a restore is allowed to delete or replace is what its
//! rescue holds. Immediately before each unlink or replacing rename, the
//! file is read through the very handle the step acts on and compared with
//! the digest the rescue recorded for that path (`RescueDigests`). A path the
//! rescue does not hold, or holds as something else, is not touched.
//!
//! WHY CONTENT, NOT A STAMP. An earlier version looked at each path before
//! the rescue and compared a stat stamp (size, times, inode) at the last
//! moment. A program that writes through a memory mapping, or a descriptor it
//! already holds, moves neither the modification time nor the change time of
//! a page that is already dirty, and NTFS defers the update of a file with a
//! writer open, so a stamp can say "unchanged" about a file whose bytes are
//! not the ones in the rescue (docs/HAZARDS.md S2-1). Comparing bytes with
//! the rescue's own digests needs no earlier look, so there is no ordering to
//! get wrong, no "the same stamp on a different file", and no second table
//! to keep in step with the first.
//!
//! WHERE IT RUNS. The file system layer moves the entry to a private name
//! first and calls this on the moved entry (`checkpoint-fs`
//! `rooted/displace.rs`). A writer can reuse the original name; the aside
//! name itself remains visible to same-user processes (docs/HAZARDS.md H101).
//! Existing writable handles remain a residual too (H76). On a filesystem
//! that cannot move it aside the check runs on the entry in place.
//!
//! Cost: one read of each file that is deleted or replaced (the rescue read
//! every file once already). A size that differs from the recorded one is a
//! difference without a read.

use std::io::{Read, Seek};
use std::path::Path;

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::{ByteBudget, Existing};

use super::refuse;
use crate::describe::{release_record_by_hand, RestoreIntent};
use crate::rescued::{RescueDigests, RescuedEntry};

/// Context for composing recovery advice when the last look refuses.
#[derive(Clone, Copy)]
pub(crate) struct AdviceContext<'a> {
    pub(crate) resolve_with: &'a str,
    pub(crate) intent: Option<(&'a RestoreIntent, &'a Path)>,
    pub(crate) case_insensitive: bool,
    pub(crate) apfs: Option<ApfsNamePolicy>,
}

/// What the check found wrong with a path.
#[derive(Debug, PartialEq, Eq)]
enum Mismatch<'a> {
    /// The rescue holds nothing at this path and no specific exclusion matched.
    NotRescued,
    /// The rescue's recorded ignore set matches this path.
    Ignored,
    /// The rescue holds the path under a spelling that differs only by case.
    CaseVariant(&'a str),
    /// The file exceeds the capture size limit, so a new rescue skips it too.
    OverSizeLimit { size: u64, limit: u64 },
    /// A special file: no rescue can hold one.
    Special,
    /// The rescue holds something else, or the bytes differ, or they could
    /// not be read to be compared.
    Changed,
}

fn classify_missing<'a>(
    rescued: &'a RescueDigests,
    rel: &str,
    size: Option<u64>,
    case_insensitive: bool,
    apfs: Option<ApfsNamePolicy>,
) -> Mismatch<'a> {
    if let Some(other) = rescued.find_case_variant(rel, case_insensitive, apfs) {
        return Mismatch::CaseVariant(other);
    }
    if rescued.is_ignored(rel, apfs) {
        return Mismatch::Ignored;
    }
    let limit = ByteBudget::FILES_CONTENT.bytes;
    if let Some(size) = size.filter(|&len| len > limit) {
        return Mismatch::OverSizeLimit { size, limit };
    }
    Mismatch::NotRescued
}

/// May `rel`, which is `existing` now, be removed or replaced? `Ok` only if
/// there is nothing there, or it is what was rescued. The caller acts on the
/// entry immediately after, on the handle it was shown.
pub(crate) fn check(
    rescued: &RescueDigests,
    rel: &str,
    existing: Existing<'_>,
    what_next: &str,
    advice: AdviceContext<'_>,
) -> Result<(), CheckpointError> {
    let found = match existing {
        // Nothing to lose; a directory has its own refusal in the pass.
        Existing::Absent | Existing::Directory => return Ok(()),
        Existing::File(file) => match rescued.get(rel) {
            None => Err(classify_missing(
                rescued,
                rel,
                file.metadata().ok().map(|m| m.len()),
                advice.case_insensitive,
                advice.apfs,
            )),
            Some(RescuedEntry::File { digest, size }) => {
                file_matches(file.metadata().map(|m| m.len()), size, digest, || {
                    hash_open_file(file)
                })
            }
            Some(RescuedEntry::Link { .. }) => Err(Mismatch::Changed),
        },
        Existing::Link(target) => match rescued.get(rel) {
            None => Err(classify_missing(
                rescued,
                rel,
                None,
                advice.case_insensitive,
                advice.apfs,
            )),
            Some(RescuedEntry::Link { target: rescued }) if Some(rescued) == target => Ok(()),
            Some(_) => Err(Mismatch::Changed),
        },
        Existing::Other => Err(Mismatch::Special),
    };
    let Err(mismatch) = found else {
        // Verified at rest: nothing has been removed. A harness plays the
        // program that arrives after the last look here.
        checkpoint_format::seam::pause_point("restore:verified-before-removal");
        return Ok(());
    };
    let by_hand = || {
        advice
            .intent
            .map(|(intent, control_dir)| release_record_by_hand(intent, control_dir))
    };
    let resolve_with = advice.resolve_with;
    let (how, next_steps, manual, reason): (String, String, Option<String>, &'static str) =
        match mismatch {
            Mismatch::Changed => (
                "was changed after the rescue was taken".to_string(),
                format!(
                    "{resolve_with} Recovery takes a new rescue that includes this path and \
                     carries on."
                ),
                None,
                "changed",
            ),
            Mismatch::Special => (
                "is a special file, which no rescue holds".to_string(),
                format!(
                    "No rescue can capture a special file, so `--continue` will refuse again \
                     while it stays here. Move or remove {rel} yourself first, or use `--abort` \
                     if going back leaves this path alone. {resolve_with}"
                ),
                by_hand(),
                "special-file",
            ),
            Mismatch::Ignored => (
                "is not in the rescue because it matches a `.ckptignore` pattern".to_string(),
                format!(
                    "A new rescue using the same ignore patterns will skip {rel} again, so \
                     `--continue` will repeat this refusal. Move or remove {rel} yourself (or \
                     stop ignoring it if the pattern came from this tree's `.ckptignore`), or \
                     use `--abort` if going back leaves this path alone. {resolve_with}"
                ),
                by_hand(),
                "ignored",
            ),
            Mismatch::CaseVariant(rescued_path) => (
                format!(
                    "is not in the rescue under this spelling (the rescue holds \
                     {rescued_path:?}, differing only by case)"
                ),
                format!(
                    "A new rescue will record {rescued_path:?} under that spelling again, so \
                     `--continue` will repeat this refusal. Rename or move {rel} yourself first, \
                     or use `--abort` if going back leaves this path alone. {resolve_with}"
                ),
                by_hand(),
                "case-mismatch",
            ),
            Mismatch::OverSizeLimit { size, limit } => (
                format!(
                    "is not in the rescue because its size ({size} bytes) exceeds the \
                     {limit}-byte capture limit"
                ),
                format!(
                    "A new rescue will skip {rel} again while it exceeds the capture size limit, \
                     so `--continue` will repeat this refusal. Move or remove {rel} yourself \
                     first, or use `--abort` if going back leaves this path alone. {resolve_with}"
                ),
                by_hand(),
                "over-size-limit",
            ),
            Mismatch::NotRescued => (
                "is not in the rescue (it was created after the rescue was taken, or the rescue \
                 skipped it: it matches a `.ckptignore` pattern, is over the size limit, or \
                 could not be read)"
                    .to_string(),
                format!(
                    "{resolve_with} If {rel} was created after the rescue, a new rescue includes \
                     it and recovery carries on. If the rescue skipped it (because it matches \
                     `.ckptignore`, exceeds the size limit, or could not be read), a new rescue \
                     will skip it again and `--continue` will repeat this refusal until you move, \
                     remove, or make {rel} readable."
                ),
                by_hand(),
                "not-rescued",
            ),
        };
    let mut detail = JsonObject::from([
        ("path", JsonValue::from(rel)),
        ("reason", JsonValue::from(reason)),
    ]);
    let hand_suffix = match manual {
        Some(steps) => {
            detail.set("recover", JsonValue::from(steps.as_str()));
            format!("\n{steps}")
        }
        None => String::new(),
    };
    Err(refuse(
        "restore/changed-after-rescue",
        format!(
            "refusing to {what_next} {rel}: it {how}, so what it holds now is in no rescue. \
             This path was not deleted or overwritten. Earlier paths may already have been deleted \
             or overwritten. The restore stops here and its record stays. {next_steps}{hand_suffix}"
        ),
        detail,
    ))
}

/// Refusal for the APFS pre-intent rescue coverage check (nothing was changed
/// yet). Names why the rescue missed `path` when known, and includes
/// `release_record_by_hand` if this run was superseding a stranded intent.
pub(crate) fn pre_intent_missing(
    rescued: &RescueDigests,
    path: &str,
    case_insensitive: bool,
    apfs: Option<ApfsNamePolicy>,
    prior: Option<(&RestoreIntent, &Path)>,
) -> CheckpointError {
    let why = if let Some(other) = rescued.find_case_variant(path, case_insensitive, apfs) {
        format!(
            "the rescue recorded {other:?} instead (differing only by case); a new rescue will \
             record that spelling again, so rename or move {path:?} yourself before retrying"
        )
    } else if rescued.is_ignored(path, apfs) {
        "it matches a `.ckptignore` pattern, so a new rescue will skip it again; move or remove \
         it (or stop ignoring it) before retrying"
            .to_string()
    } else {
        "it may be ignored by `.ckptignore`, over the capture size limit, unreadable, or a \
         special file; a new rescue will skip it again until you move, remove, or make it readable"
            .to_string()
    };
    let mut detail = JsonObject::from([("path", JsonValue::from(path))]);
    let hand_suffix = match prior {
        Some((intent, control_dir)) => {
            let steps = release_record_by_hand(intent, control_dir);
            detail.set("recover", JsonValue::from(steps.as_str()));
            format!("\n{steps}")
        }
        None => String::new(),
    };
    refuse(
        "restore/changed-after-rescue",
        format!(
            "the rescue did not capture {path:?}, so the restore cannot change it ({why}). \
             Nothing was changed.{hand_suffix}"
        ),
        detail,
    )
}

/// Is a file of this length and these bytes the one the rescue recorded?
/// `length` and `digest_of` are what reading the open file gave; either
/// failing is "cannot tell", which is a refusal, never a pass.
fn file_matches<'a>(
    length: std::io::Result<u64>,
    rescued_size: u64,
    rescued_digest: &[u8; 32],
    digest_of: impl FnOnce() -> std::io::Result<[u8; 32]>,
) -> Result<(), Mismatch<'a>> {
    match length {
        Ok(length) if length == rescued_size => {}
        _ => return Err(Mismatch::Changed),
    }
    match digest_of() {
        Ok(now) if now == *rescued_digest => Ok(()),
        _ => Err(Mismatch::Changed),
    }
}

/// The SHA-256 of an open file's bytes from the start, through a duplicate of
/// the handle. Shared with `ws reclaim`, whose delete makes the same last look
/// on the handle it removes (docs/HAZARDS.md H75).
pub fn hash_open_file(file: &std::fs::File) -> std::io::Result<[u8; 32]> {
    use sha2::Digest;
    let mut reader = file.try_clone()?;
    reader.seek(std::io::SeekFrom::Start(0))?;
    let mut hasher = sha2::Sha256::new();
    let mut chunk = [0u8; 32 * 1024];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hasher.update(&chunk[..n]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::describe::{AnnouncedTotals, RestorePhase};
    use std::io::Write;

    fn scratch(tag: &str) -> checkpoint_testdir::TestDir {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-rescue-check-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        checkpoint_testdir::TestDir::adopt(dir)
    }

    fn digest_of_bytes(bytes: &[u8]) -> [u8; 32] {
        use sha2::Digest;
        sha2::Sha256::digest(bytes).into()
    }

    fn table(path: &str, bytes: &[u8]) -> RescueDigests {
        let mut payload = JsonObject::new();
        let hex: String = digest_of_bytes(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        payload.set(
            "entries",
            JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(path)),
                ("kind", JsonValue::from("file")),
                ("hash", JsonValue::from(hex)),
                ("size", JsonValue::Int(bytes.len() as i64)),
            ]))]),
        );
        RescueDigests::from_payload(&JsonValue::Object(payload))
    }

    fn sample_intent() -> RestoreIntent {
        RestoreIntent {
            phase: RestorePhase::Deleting,
            root: "/work".to_string(),
            root_id: "r2-00000000000000000000000000000000".to_string(),
            rescue_ref: "pre-load-1206@abcd1234".to_string(),
            rescue_head: Some("pre-load-1206".to_string()),
            announced: AnnouncedTotals {
                count: 1,
                total_bytes: 10,
                overwrite_count: 0,
                overwrite_bytes: 0,
            },
            confirmed_unusual: true,
            unusual_reasons: vec![],
            planned_deletes: vec!["x".to_string()],
            planned_writes: vec![],
            plan_digest: None,
            started_at: "2026-01-01T00:00:00.000Z".to_string(),
            finished_at: None,
            lineage: None,
        }
    }

    fn verdict(rescued: &RescueDigests, rel: &str, existing: Existing<'_>) -> Option<String> {
        check(
            rescued,
            rel,
            existing,
            "delete",
            AdviceContext {
                resolve_with: "Run `ckpt load --continue`.",
                intent: None,
                case_insensitive: false,
                apfs: None,
            },
        )
        .err()
        .map(|e| e.message)
    }

    fn verdict_with_intent(
        rescued: &RescueDigests,
        rel: &str,
        existing: Existing<'_>,
        case_insensitive: bool,
        apfs: Option<ApfsNamePolicy>,
    ) -> CheckpointError {
        let intent = sample_intent();
        let control = Path::new("/store/restore");
        check(
            rescued,
            rel,
            existing,
            "delete",
            AdviceContext {
                resolve_with: "Run `ckpt load --continue` (or `ckpt load --abort`).",
                intent: Some((&intent, control)),
                case_insensitive,
                apfs,
            },
        )
        .unwrap_err()
    }

    #[test]
    fn the_same_bytes_pass_whatever_the_times_say_and_other_bytes_do_not() {
        let dir = scratch("bytes");
        let path = dir.join("f.txt");
        std::fs::write(&path, b"content").unwrap();
        let rescued = table("f.txt", b"content");
        let file = std::fs::File::open(&path).unwrap();
        assert_eq!(verdict(&rescued, "f.txt", Existing::File(&file)), None);

        // Same length, different bytes: the case a stamp can miss.
        std::fs::write(&path, b"CONTENT").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let said = verdict(&rescued, "f.txt", Existing::File(&file)).expect("refused");
        assert!(said.contains("was changed after the rescue"), "{said}");
        assert!(
            said.contains("This path was not deleted or overwritten"),
            "{said}"
        );
        assert!(
            said.contains("Earlier paths may already have been deleted or overwritten"),
            "{said}"
        );
        assert!(
            !said.contains("Nothing was deleted or overwritten"),
            "{said}"
        );
        assert!(said.contains("`ckpt load --continue`"), "{said}");
        assert!(
            said.contains("Recovery takes a new rescue that includes this path and carries on."),
            "{said}"
        );

        // Different length: refused without needing the bytes.
        std::fs::write(&path, b"content, longer").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        assert!(verdict(&rescued, "f.txt", Existing::File(&file)).is_some());

        // And back to the original bytes: nothing would be lost.
        std::fs::write(&path, b"content").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        assert_eq!(verdict(&rescued, "f.txt", Existing::File(&file)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path the rescue does not hold is refused, and says why without
    /// falsely promising a new rescue will always include it.
    #[test]
    fn a_path_with_no_rescue_row_is_refused() {
        let dir = scratch("unrescued");
        let path = dir.join("f.txt");
        std::fs::write(&path, b"content").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let said =
            verdict(&RescueDigests::empty(), "f.txt", Existing::File(&file)).expect("refused");
        assert!(said.contains("is not in the rescue"), "{said}");
        assert!(
            !said.contains("Recovery takes a new rescue that includes this path"),
            "{said}"
        );
        let said =
            verdict(&RescueDigests::empty(), "ln", Existing::Link(Some("t"))).expect("refused");
        assert!(said.contains("is not in the rescue"), "{said}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No rescue holds a special file, so one is never removed or replaced,
    /// and the advice never claims a new rescue will include it.
    #[test]
    fn a_special_file_is_always_refused() {
        let err = verdict_with_intent(
            &RescueDigests::empty(),
            "fifo",
            Existing::Other,
            false,
            None,
        );
        assert!(err.message.contains("special file"), "{}", err.message);
        assert!(
            !err.message
                .contains("Recovery takes a new rescue that includes this path"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("No rescue can capture a special file")
                && err.message.contains("By hand, nothing is deleted:"),
            "{}",
            err.message
        );
        assert!(err.detail.get("recover").is_some());

        let rescued = table("fifo", b"x");
        let said = verdict(&rescued, "fifo", Existing::Other).expect("refused");
        assert!(said.contains("special file"), "{said}");
    }

    /// Ignored paths get explicit `.ckptignore` advice and by-hand steps,
    /// never claiming a new rescue will capture them.
    #[test]
    fn an_ignored_path_gets_accurate_ignore_advice_and_by_hand_way_out() {
        let dir = scratch("ignored");
        let path = dir.join("secret.tmp");
        std::fs::write(&path, b"secret").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let payload = JsonValue::Object(JsonObject::from([
            (
                "ignore",
                JsonValue::Object(JsonObject::from([
                    ("source", JsonValue::from(".ckptignore")),
                    ("patterns", JsonValue::Array(vec![JsonValue::from("*.tmp")])),
                ])),
            ),
            ("entries", JsonValue::Array(vec![])),
        ]));
        let rescued = RescueDigests::from_payload(&payload);
        let err = verdict_with_intent(&rescued, "secret.tmp", Existing::File(&file), false, None);
        assert!(
            err.message.contains("is not in the rescue")
                && err.message.contains(".ckptignore")
                && err.message.contains("will skip secret.tmp again")
                && err.message.contains("By hand, nothing is deleted:"),
            "{}",
            err.message
        );
        assert!(
            !err.message
                .contains("Recovery takes a new rescue that includes this path"),
            "{}",
            err.message
        );
        assert_eq!(
            err.detail.get("reason").and_then(JsonValue::as_str),
            Some("ignored")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Case-fold mismatch advice fires ONLY on case-insensitive destinations
    /// (case-insensitive APFS or other case-insensitive destinations), never on
    /// case-sensitive ones where `Foo.txt` and `foo.txt` are distinct files.
    #[cfg(not(windows))]
    #[test]
    fn a_case_fold_mismatch_fires_only_on_case_insensitive_destinations() {
        let dir = scratch("case");
        let path = dir.join("foo.txt");
        std::fs::write(&path, b"content").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let rescued = table("Foo.txt", b"content");

        // Case-sensitive destination (e.g. Linux ext4): NOT a case mismatch.
        let sensitive =
            verdict_with_intent(&rescued, "foo.txt", Existing::File(&file), false, None);
        assert_eq!(
            sensitive.detail.get("reason").and_then(JsonValue::as_str),
            Some("not-rescued"),
            "{}",
            sensitive.message
        );
        assert!(
            !sensitive.message.contains("differing only by case")
                && !sensitive.message.contains("Foo.txt"),
            "{}",
            sensitive.message
        );

        // Case-insensitive non-APFS destination (NTFS fold).
        let ntfs_folded =
            verdict_with_intent(&rescued, "foo.txt", Existing::File(&file), true, None);
        assert!(
            ntfs_folded.message.contains("Foo.txt")
                && ntfs_folded.message.contains("differing only by case")
                && ntfs_folded.message.contains("By hand, nothing is deleted:"),
            "{}",
            ntfs_folded.message
        );
        assert!(
            !ntfs_folded
                .message
                .contains("Recovery takes a new rescue that includes this path"),
            "{}",
            ntfs_folded.message
        );
        assert_eq!(
            ntfs_folded.detail.get("reason").and_then(JsonValue::as_str),
            Some("case-mismatch")
        );

        // Case-insensitive APFS destination (APFS component matcher).
        let apfs_folded = verdict_with_intent(
            &rescued,
            "foo.txt",
            Existing::File(&file),
            false,
            Some(ApfsNamePolicy::CONSERVATIVE),
        );
        assert_eq!(
            apfs_folded.detail.get("reason").and_then(JsonValue::as_str),
            Some("case-mismatch"),
            "{}",
            apfs_folded.message
        );
        assert!(
            apfs_folded.message.contains("Foo.txt"),
            "{}",
            apfs_folded.message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue #65 item 1: on a case-insensitive destination off APFS (e.g.
    /// Linux vfat/exFAT/SMB/ntfs3/casefold ext4 or Windows NTFS), a rescue
    /// table built with `case_insensitive = true` accepts a case-variant path
    /// whose bytes match and reports `changed` (not `not-rescued`) if edited
    /// after rescue; with `case_insensitive = false`, exact-name refusal is
    /// unchanged.
    #[test]
    fn folded_rescue_table_accepts_case_variant_and_catches_late_edit() {
        let dir = scratch("folded-check");
        let path = dir.join("f.txt");
        std::fs::write(&path, b"edited-before-rescue").unwrap();
        let make_payload = |rel: &str, bytes: &[u8]| {
            let hex: String = digest_of_bytes(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            JsonValue::Object(JsonObject::from([(
                "entries",
                JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(rel)),
                    ("kind", JsonValue::from("file")),
                    ("hash", JsonValue::from(hex)),
                    ("size", JsonValue::Int(bytes.len() as i64)),
                ]))]),
            )]))
        };
        let raw = make_payload("SUB/f.txt", b"edited-before-rescue");
        let folded = RescueDigests::from_payload_for(&raw, true);
        let exact = RescueDigests::from_payload_for(&raw, false);

        let file = std::fs::File::open(&path).unwrap();
        let intent = sample_intent();
        let control = Path::new("/store/restore");
        let ci_advice = AdviceContext {
            resolve_with: "Run `ckpt restore-files --continue`.",
            intent: Some((&intent, control)),
            case_insensitive: true,
            apfs: None,
        };
        assert!(check(
            &folded,
            "Sub/f.txt",
            Existing::File(&file),
            "replace",
            ci_advice
        )
        .is_ok());

        // An edit after rescue still refuses with `changed`, never `case-mismatch`.
        std::fs::write(&path, b"edited-after-rescue!").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let changed = check(
            &folded,
            "Sub/f.txt",
            Existing::File(&file),
            "replace",
            ci_advice,
        )
        .unwrap_err();
        assert_eq!(changed.code, "restore/changed-after-rescue");
        assert_eq!(
            changed.detail.get("reason").and_then(JsonValue::as_str),
            Some("changed"),
            "{}",
            changed.message
        );

        // Case-sensitive volume: exact-name table refuses `Sub/f.txt` as `not-rescued`.
        std::fs::write(&path, b"edited-before-rescue").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let exact_err =
            verdict_with_intent(&exact, "Sub/f.txt", Existing::File(&file), false, None);
        assert_eq!(
            exact_err.detail.get("reason").and_then(JsonValue::as_str),
            Some("not-rescued"),
            "{}",
            exact_err.message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_there_and_a_directory_need_no_rescue() {
        assert_eq!(
            verdict(&RescueDigests::empty(), "x", Existing::Absent),
            None
        );
        assert_eq!(
            verdict(&RescueDigests::empty(), "x", Existing::Directory),
            None
        );
    }

    #[test]
    fn a_link_must_have_the_rescued_target() {
        let mut payload = JsonObject::new();
        payload.set(
            "entries",
            JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from("ln")),
                ("kind", JsonValue::from("link")),
                ("target", JsonValue::from("a")),
            ]))]),
        );
        let rescued = RescueDigests::from_payload(&JsonValue::Object(payload));
        assert_eq!(verdict(&rescued, "ln", Existing::Link(Some("a"))), None);
        assert!(verdict(&rescued, "ln", Existing::Link(Some("b"))).is_some());
        // A target that could not be read is not a match.
        assert!(verdict(&rescued, "ln", Existing::Link(None)).is_some());
        // A file where the rescue holds a link.
        let dir = scratch("link-file");
        std::fs::write(dir.join("ln"), b"x").unwrap();
        let file = std::fs::File::open(dir.join("ln")).unwrap();
        assert!(verdict(&rescued, "ln", Existing::File(&file)).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// And the converse: a link where the rescue holds a file.
    #[test]
    fn a_link_where_the_rescue_holds_a_file_is_refused() {
        let rescued = table("f.txt", b"content");
        assert!(verdict(&rescued, "f.txt", Existing::Link(Some("content"))).is_some());
    }

    /// Cannot tell is a refusal: a length that cannot be read, or bytes that
    /// cannot be read, never pass.
    #[test]
    fn a_read_that_fails_is_never_a_pass() {
        let ok = digest_of_bytes(b"x");
        let io = || std::io::Error::other("injected");
        assert_eq!(file_matches(Ok(1), 1, &ok, || Ok(ok)), Ok(()));
        assert_eq!(
            file_matches(Err(io()), 1, &ok, || Ok(ok)),
            Err(Mismatch::Changed),
            "a length that cannot be read"
        );
        assert_eq!(
            file_matches(Ok(1), 1, &ok, || Err(io())),
            Err(Mismatch::Changed),
            "bytes that cannot be read"
        );
        assert_eq!(
            file_matches(Ok(2), 1, &ok, || Ok(ok)),
            Err(Mismatch::Changed),
            "another length"
        );
        assert_eq!(
            file_matches(Ok(1), 1, &ok, || Ok(digest_of_bytes(b"y"))),
            Err(Mismatch::Changed),
            "another digest"
        );
    }

    /// Reading a file that cannot be read for real: a handle opened for
    /// writing only refuses the read, and that is a refusal.
    #[test]
    fn a_handle_that_cannot_be_read_is_refused() {
        let dir = scratch("unreadable");
        let path = dir.join("f.txt");
        std::fs::write(&path, b"content").unwrap();
        let rescued = table("f.txt", b"content");
        let mut write_only = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        write_only.flush().unwrap();
        assert!(verdict(&rescued, "f.txt", Existing::File(&write_only)).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
