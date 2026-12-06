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

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::Existing;

use super::refuse;
use crate::rescued::{RescueDigests, RescuedEntry};

/// What the check found wrong with a path.
#[derive(Debug, PartialEq, Eq)]
enum Mismatch {
    /// The rescue holds nothing at this path.
    NotRescued,
    /// A special file: no rescue can hold one.
    Special,
    /// The rescue holds something else, or the bytes differ, or they could
    /// not be read to be compared.
    Changed,
}

/// May `rel`, which is `existing` now, be removed or replaced? `Ok` only if
/// there is nothing there, or it is what was rescued. The caller acts on the
/// entry immediately after, on the handle it was shown.
pub(crate) fn check(
    rescued: &RescueDigests,
    rel: &str,
    existing: Existing<'_>,
    what_next: &str,
    resolve_with: &str,
) -> Result<(), CheckpointError> {
    let found = match existing {
        // Nothing to lose; a directory has its own refusal in the pass.
        Existing::Absent | Existing::Directory => return Ok(()),
        Existing::File(file) => match rescued.get(rel) {
            None => Err(Mismatch::NotRescued),
            Some(RescuedEntry::File { digest, size }) => {
                file_matches(file.metadata().map(|m| m.len()), size, digest, || {
                    hash_open_file(file)
                })
            }
            Some(RescuedEntry::Link { .. }) => Err(Mismatch::Changed),
        },
        Existing::Link(target) => match rescued.get(rel) {
            None => Err(Mismatch::NotRescued),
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
    let how = match mismatch {
        Mismatch::NotRescued => {
            "is not in the rescue (it was created after the rescue was taken, or the rescue skipped it: it matches a `.ckptignore` pattern, is over the size limit, or could not be read)"
        }
        Mismatch::Special => "is a special file, which no rescue holds",
        Mismatch::Changed => "was changed after the rescue was taken",
    };
    Err(refuse(
        "restore/changed-after-rescue",
        format!(
            "refusing to {what_next} {rel}: it {how}, so what it holds now is in no rescue. \
             This path was not deleted or overwritten. Earlier paths may already have been deleted \
             or overwritten. The restore stops here and its record stays. {resolve_with} \
             Recovery takes a new rescue that includes this path and carries on."
        ),
        JsonObject::from([("path", JsonValue::from(rel))]),
    ))
}

/// Is a file of this length and these bytes the one the rescue recorded?
/// `length` and `digest_of` are what reading the open file gave; either
/// failing is "cannot tell", which is a refusal, never a pass.
fn file_matches(
    length: std::io::Result<u64>,
    rescued_size: u64,
    rescued_digest: &[u8; 32],
    digest_of: impl FnOnce() -> std::io::Result<[u8; 32]>,
) -> Result<(), Mismatch> {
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
    use std::io::Write;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-rescue-check-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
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

    fn verdict(rescued: &RescueDigests, rel: &str, existing: Existing<'_>) -> Option<String> {
        check(
            rescued,
            rel,
            existing,
            "delete",
            "Run `ckpt load --continue`.",
        )
        .err()
        .map(|e| e.message)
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

        // Different length: refused without needing the bytes.
        std::fs::write(&path, b"content, longer").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        assert!(verdict(&rescued, "f.txt", Existing::File(&file)).is_some());

        // And back to the original bytes: nothing would be lost.
        std::fs::write(&path, b"content").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        assert_eq!(verdict(&rescued, "f.txt", Existing::File(&file)), None);
    }

    /// A path the rescue does not hold is refused, and says why.
    #[test]
    fn a_path_with_no_rescue_row_is_refused() {
        let dir = scratch("unrescued");
        let path = dir.join("f.txt");
        std::fs::write(&path, b"content").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let said =
            verdict(&RescueDigests::empty(), "f.txt", Existing::File(&file)).expect("refused");
        assert!(said.contains("is not in the rescue"), "{said}");
        let said =
            verdict(&RescueDigests::empty(), "ln", Existing::Link(Some("t"))).expect("refused");
        assert!(said.contains("is not in the rescue"), "{said}");
    }

    /// No rescue holds a special file, so one is never removed or replaced,
    /// whether or not anything was there at the time of the rescue.
    #[test]
    fn a_special_file_is_always_refused() {
        let said = verdict(&RescueDigests::empty(), "fifo", Existing::Other).expect("refused");
        assert!(said.contains("special file"), "{said}");
        let rescued = table("fifo", b"x");
        let said = verdict(&rescued, "fifo", Existing::Other).expect("refused");
        assert!(said.contains("special file"), "{said}");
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
    }
}
