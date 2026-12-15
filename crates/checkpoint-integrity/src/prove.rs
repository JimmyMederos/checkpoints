//! DOES THIS CHECKPOINT ACTUALLY COME BACK? The rehearsal restores one
//! checkpoint into a scratch directory through the REAL materializer —
//! `TreeManifest` → `plan_reconcile` → `scratch_materialize`, the same
//! planner/materializer a live restore will run (anything
//! less rehearses the wrong play) — then re-reads every manifest entry off
//! the disk and re-hashes it HERE, because the materializer's own report is
//! the claim under test, never the evidence.
//!
//! Three verdicts, never two: `proved` | `not-proved` | `cannot-tell`, and
//! the CLI exit code carries them (0 / 1 / 3).
//!
//! ## What this reuses and what it classifies
//!
//! - The scratch write pass is `checkpoint_reconcile::scratch_materialize`
//!   over a witnessed-empty directory (`ScratchMaterializeAuthority`), so a
//!   rehearsal can never touch a byte outside the scratch — a structural
//!   property of the authority.
//! - A corrupt or missing object surfaces as a `Failed` outcome with a
//!   `cas/*` code and becomes `prove/restore-refused` (not proved) with the
//!   cause carried whole. An object the restore could not READ (an errno
//!   verify calls cannot-tell, or our own size budget) is classified the
//!   way verify classifies it: `prove/restore-cannot-tell` (exit 3), never
//!   "not proved" (H126). Damage outranks cannot-tell, as in the verdict.
//! - **Links and modes EXECUTE in the rehearsal.** Link entries are created
//!   with their targets
//!   verbatim (A5) and fresh-write mode claims are chmod'd on
//!   (`Written.mode_applied`), so prove now exercises the same effects real
//!   FILES recovery will perform. Read-back verifies both off the DISK,
//!   never off the materializer's report: a link is re-read with
//!   `readlink` and compared verbatim against the manifest's claim
//!   a mode is re-observed with
//!   the same lstat as before. An `Unsupported` outcome — no effect in the
//!   current vocabulary produces one — is read back as `cannot-tell` with
//!   the reason named, NEVER as `missing` (that would call a healthy
//!   checkpoint damaged) and never as `matched` (that would fake a
//!   verdict): a rehearsal that could not exercise an effect the real
//!   recovery performs says so in the verdict. The conformance corpus
//!   captures zero links, so no expected answer exercises the link rows.
//! - **`restore_summary.written` counts files and links**: the rehearsal
//!   creates links, and each link creation counts in `written`.
//!   Corpus-safe (zero
//!   links): no expected answer changes.
//! - **No quarantine on read:** the read-only CAS nucleus leaves a corrupt
//!   object in place, so a `cas/corrupt-object` cause carries
//!   `quarantined: null` and the message spelling
//!   `; not quarantined (read-only nucleus)`. The corpus comparator
//!   tolerates exactly those two leaves.
//! - **Mode and link-target observation leave the handle layer for one bare
//!   call each** on the scratch path: `std::fs::symlink_metadata` for the
//!   mode bits (`EntryMeta` carries kind+len but no mode bits here, and
//!   the mode is read off the same `lstat` the existence check uses)
//!   and `std::fs::read_link` for the link target (checkpoint-fs exposes no
//!   read-link primitive here, and `readlink` follows nothing).
//!   The path is authority-owned scratch and the entry path is C5-validated;
//!   neither call follows the terminal component, so A5 holds. Content reads
//!   stay fully handle-contained through `RootedDir`.
//! - **Read-back error spellings:** `RootedDir` refuses `fs/type-mismatch`
//!   where a plain filesystem read would hit a raw errno — a directory at a
//!   file's path maps onto `EISDIR`, a non-directory walk component onto
//!   `ENOTDIR` (the same mapping verify makes for a directory at an object
//!   path). A symlink planted at a manifest path is `cannot-tell` here
//!   rather than followed and hashed (possibly outside the scratch):
//!   hardening per FS-THREAT-MODEL C3, reachable only on a hostile tree.
//! - **No control directory.** The materializer writes effects only, so
//!   there is nothing to sweep afterwards.
//! - `captured_for` on the plan's root override is the payload's
//!   `root_id` (or null); the value never
//!   reaches the prove result either way.

use std::path::{Path, PathBuf};

use checkpoint_format::value::JsonValue;
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;

pub const PROVE_SCHEMA_VERSION: i64 = 1;

/// Every entry came back byte-for-byte.
pub const PROVED: &str = "proved";
/// At least one did not.
pub const NOT_PROVED: &str = "not-proved";
/// Something could not be checked, so nothing is being claimed.
pub const PROVE_CANNOT_TELL: &str = "cannot-tell";

/// Per-entry outcomes. `matched` is the only one
/// that is good news.
pub const ENTRY_MATCHED: &str = "matched";
pub const ENTRY_WRONG_BYTES: &str = "wrong-bytes";
pub const ENTRY_MISSING: &str = "missing";
pub const ENTRY_CANNOT_TELL: &str = "cannot-tell";

/// How many mismatched entries the TEXT render names before it counts the
/// rest.
pub const ENTRY_SAMPLE: usize = 10;

/// The five refusal codes this verb raises on its own authority (the rest
/// arrive from the store walk underneath).
const NO_FILES_LANE: &str = "prove/no-files-lane";
const RESTORE_REFUSED: &str = "prove/restore-refused";
const RESTORE_CANNOT_TELL: &str = "prove/restore-cannot-tell";
const TARGET_INSIDE_STORE: &str = "prove/target-inside-store";
const TARGET_NOT_EMPTY: &str = "prove/target-not-empty";

/// The refusal codes that mean "could not find out", not "did not come
/// back": the CLI exits 3 for them.
pub const CANNOT_TELL_CODES: [&str; 1] = [RESTORE_CANNOT_TELL];

/// Where to rehearse: the absolute target and whether this run made it up
/// (temporary) or the operator named it (`--into`).
struct ResolvedTarget {
    path: PathBuf,
    display: String,
    temporary: bool,
}

/// Rehearse a restore and check the bytes that land.
///
/// `reference` is the checkpoint (`None` means the head you are on).
/// `into` is a target directory that MUST be empty or absent; absent it, a
/// fresh temporary one is made under the OS temp dir and removed again
/// unless `keep`. `root` is the live tree to compare against at the end
/// (READ only); `None` skips the comparison (`--no-tree`).
///
/// The store is only ever READ — by BOTH target branches: an `--into`
/// directory and the minted temporary scratch alike pass the canonicalized
/// inside-store refusal, so a symlinked alias of the store or a TMPDIR
/// pointed into it is refused, never written (N-1). The scratch is written
/// through the
/// witnessed-empty authority and — when temporary and not kept — removed
/// even when this returns an error (the ECMAScript `finally`).
pub fn prove_checkpoint(
    store: &StoreReader,
    reference: Option<&str>,
    into: Option<&Path>,
    keep: bool,
    root: Option<&Path>,
    now: impl Fn() -> f64,
) -> Result<JsonValue, Error> {
    orchestration::prove_inner(
        store,
        reference,
        into,
        keep,
        root,
        &now,
        None,
        &remove_scratch,
    )
}

/// Remove the scratch copy. On Windows a program that has a lease on a file in
/// it can keep the removal waiting for ever. The removal of a large copy has no
/// other limit of its own, so it gets long enough for any, and one that does
/// not end is reported as a failed one is (the thread ends with the process).
fn remove_scratch(path: &Path) -> std::io::Result<()> {
    // The removal may wait for another program; this thread does not wait
    // with it for ever.
    const LONGEST: std::time::Duration = std::time::Duration::from_secs(600);
    if !cfg!(windows) {
        // waits: no, not Windows.
        return std::fs::remove_dir_all(path);
    }
    let (tell, told) = std::sync::mpsc::channel();
    let scratch = path.to_path_buf();
    std::thread::Builder::new()
        .name("ckpt-remove-scratch".into())
        // waits: yes, see above.
        .spawn(move || tell.send(std::fs::remove_dir_all(scratch)))?;
    told.recv_timeout(LONGEST).unwrap_or_else(|_| {
        Err(std::io::Error::other(format!(
            "its removal had not ended after {} s",
            LONGEST.as_secs()
        )))
    })
}

/// `prove_checkpoint` with a test-only sabotage hook fired against the
/// scratch directory after materialization and before read-back — the only
/// way to exercise the missing/cannot-tell read-back rows without faking a
/// verdict. Not part of the operator surface.
#[doc(hidden)]
pub fn prove_checkpoint_for_testing(
    store: &StoreReader,
    reference: Option<&str>,
    into: Option<&Path>,
    keep: bool,
    root: Option<&Path>,
    now: impl Fn() -> f64,
    sabotage: Option<&dyn Fn(&Path)>,
) -> Result<JsonValue, Error> {
    orchestration::prove_inner(
        store,
        reference,
        into,
        keep,
        root,
        &now,
        sabotage,
        &remove_scratch,
    )
}

/// `prove_checkpoint` with the scratch removal injected, so the
/// cleanup-failed reporting path is testable without depending on file
/// permissions. Not part of the operator surface.
#[doc(hidden)]
pub fn prove_checkpoint_with_cleanup_for_testing(
    store: &StoreReader,
    reference: Option<&str>,
    into: Option<&Path>,
    keep: bool,
    root: Option<&Path>,
    now: impl Fn() -> f64,
    cleanup: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Result<JsonValue, Error> {
    orchestration::prove_inner(store, reference, into, keep, root, &now, None, cleanup)
}

mod compare;
mod orchestration;
mod readback;
mod render;
mod target;
#[cfg(test)]
mod tests;

pub fn render_prove(result: &JsonValue) -> Vec<String> {
    render::render_prove(result)
}
