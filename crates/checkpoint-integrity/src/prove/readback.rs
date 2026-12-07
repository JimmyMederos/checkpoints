use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::CheckpointError;
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use checkpoint_reconcile::{EntryOutcome, ManifestEntry, TreeManifest, MODE_MASK};

use super::{ENTRY_CANNOT_TELL, ENTRY_MATCHED, ENTRY_MISSING, ENTRY_WRONG_BYTES};
/// The read-back tally: rows plus the `files`/`links`/`bytes` counters
/// with their exact increment points.
pub(super) struct ReadBack {
    pub(super) rows: Vec<JsonValue>,
    pub(super) files: u64,
    pub(super) links: u64,
    pub(super) bytes: u64,
}

/// READ THE DISK. Not the materializer's report — that is the claim being
/// tested. Every manifest entry is re-read from the scratch and re-hashed
/// here, so the verdict comes from the bytes that landed. `accounts` is the
/// materializer's per-path account, consulted ONLY to name an effect the
/// rehearsal could not exercise (an `Unsupported` outcome) instead of
/// guessing at the disk.
/// Entries per read-back work unit: big enough to amortize scheduling, small
/// enough that the pool balances a tree with a few huge files.
const READBACK_CHUNK: usize = 64;

pub(super) fn read_back(
    manifest: &TreeManifest,
    root: &PlatformRootedDir,
    accounts: &std::collections::HashMap<&str, &EntryOutcome>,
) -> ReadBack {
    // Contiguous chunks are read and hashed concurrently through the held
    // scratch handle, then concatenated IN MANIFEST ORDER: the rows and the
    // counters are exactly what the sequential loop produced (every entry's
    // verdict depends only on its own bytes on disk).
    let chunks: Vec<&[ManifestEntry]> = manifest.entries().chunks(READBACK_CHUNK).collect();
    let parts = checkpoint_reconcile::parallel_map(
        &chunks,
        checkpoint_reconcile::default_write_threads(),
        |chunk| read_back_chunk(root, chunk, accounts),
    );
    let mut merged = ReadBack {
        rows: Vec::new(),
        files: 0,
        links: 0,
        bytes: 0,
    };
    for part in parts {
        merged.rows.extend(part.rows);
        merged.files += part.files;
        merged.links += part.links;
        merged.bytes += part.bytes;
    }
    merged
}

/// The sequential read-back of one contiguous run of manifest entries.
fn read_back_chunk(
    root: &PlatformRootedDir,
    entries: &[ManifestEntry],
    accounts: &std::collections::HashMap<&str, &EntryOutcome>,
) -> ReadBack {
    let mut rows = Vec::new();
    let mut files = 0u64;
    let mut links = 0u64;
    let mut bytes = 0u64;
    let mode_observable = !cfg!(windows);

    for entry in entries {
        let ManifestEntry::File {
            path,
            hash,
            size,
            mode,
        } = entry
        else {
            // A link entry. `links` counts BEFORE the check.
            links += 1;
            let (path, claimed) = match entry {
                ManifestEntry::Link { path, target } => (path.as_str(), target.as_str()),
                ManifestEntry::File { .. } => unreachable!("the else of a File match"),
            };
            rows.push(prove_link(root, path, claimed, accounts.get(path).copied()));
            continue;
        };

        // The lstat through the held scratch handle: absence is the entry NOT
        // COMING BACK (the failure this verb exists to catch); anything else
        // is a question it could not answer. Neither becomes a pass. On Unix
        // the same handle-relative lstat carries the masked mode bits.
        let meta = match root.metadata(path) {
            Ok(None) => {
                rows.push(row(&[
                    ("path", JsonValue::from(path.as_str())),
                    ("state", JsonValue::from(ENTRY_MISSING)),
                    (
                        "detail",
                        JsonValue::from("the restore did not produce this file"),
                    ),
                ]));
                continue;
            }
            Ok(Some(meta)) => meta,
            Err(error) => {
                rows.push(row(&[
                    ("path", JsonValue::from(path.as_str())),
                    ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                    (
                        "detail",
                        JsonValue::from(format!("{} reading it back", readback_code(&error))),
                    ),
                ]));
                continue;
            }
        };
        let observed_mode = meta.mode.map(|m| m & MODE_MASK);
        files += 1;

        // A file that landed and cannot be read is cannot-tell, never a
        // match. The only way to earn `matched` in this loop is for the
        // bytes to be read and to hash to the manifest's own address.
        let (hashed_bytes, hashed) = match root.hash_file_streaming(path, ByteBudget::FILES_CONTENT)
        {
            Ok(None) => {
                // Vanished between lstat and open: the `open()` ENOENT,
                // which is cannot-tell at THIS step (missing only comes from
                // the lstat step).
                rows.push(row(&[
                    ("path", JsonValue::from(path.as_str())),
                    ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                    (
                        "detail",
                        JsonValue::from("ENOENT reading the restored file"),
                    ),
                ]));
                continue;
            }
            Ok(Some((outcome, hex))) => (outcome.bytes, hex),
            Err(error) => {
                rows.push(row(&[
                    ("path", JsonValue::from(path.as_str())),
                    ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                    (
                        "detail",
                        JsonValue::from(format!(
                            "{} reading the restored file",
                            readback_code(&error)
                        )),
                    ),
                ]));
                continue;
            }
        };
        bytes += hashed_bytes;

        if hash.as_deref() != Some(hashed.as_str()) {
            // `expected: entry.hash` — absent from the JSON when the manifest
            // carries no hash claim (ECMAScript `undefined` is dropped by stringify).
            let mut finding = vec![
                ("path", JsonValue::from(path.as_str())),
                ("state", JsonValue::from(ENTRY_WRONG_BYTES)),
            ];
            if let Some(expected) = hash {
                finding.push(("expected", JsonValue::from(expected.as_str())));
            }
            finding.push(("actual", JsonValue::from(hashed.as_str())));
            finding.push((
                "detail",
                JsonValue::from(format!(
                    "restored {hashed_bytes} byte(s) hashing to {}, manifest says {}",
                    slice12(Some(hashed.as_str())),
                    slice12(hash.as_deref())
                )),
            ));
            rows.push(row(&finding));
            continue;
        }
        if *size != Some(hashed_bytes) {
            // Unreachable while sha256 holds, and kept because "the hash
            // matched so the size must have" is a proof about the hash
            // function rather than about this store. It costs one
            // comparison.
            rows.push(row(&[
                ("path", JsonValue::from(path.as_str())),
                ("state", JsonValue::from(ENTRY_WRONG_BYTES)),
                (
                    "detail",
                    JsonValue::from(format!(
                        "restored {hashed_bytes} byte(s), manifest says {}",
                        size.map(|size| size.to_string())
                            .unwrap_or_else(|| "undefined".to_string())
                    )),
                ),
            ]));
            continue;
        }
        let mut matched = vec![
            ("path", JsonValue::from(path.as_str())),
            ("state", JsonValue::from(ENTRY_MATCHED)),
        ];
        matched.extend(mode_verdict(*mode, observed_mode, mode_observable));
        rows.push(row(&matched));
    }
    ReadBack {
        rows,
        files,
        links,
        bytes,
    }
}

/// `proveLink`: read the restored link back
/// WITHOUT following it and compare the target verbatim, as the manifest
/// stored it — a link that points somewhere else is a restored tree that
/// behaves differently from the captured one. The verdict comes from the
/// disk; the materializer's account is consulted first ONLY so an effect
/// the rehearsal could not exercise is named rather than guessed at.
fn prove_link(
    root: &PlatformRootedDir,
    path: &str,
    claimed: &str,
    outcome: Option<&EntryOutcome>,
) -> JsonValue {
    match outcome {
        Some(EntryOutcome::Linked { .. }) => {}
        Some(EntryOutcome::Unsupported { reason, .. }) => {
            // A rehearsal that could not exercise an effect the real
            // recovery performs says so — never missing (not damage), never
            // matched (not a fake pass).
            return row(&[
                ("path", JsonValue::from(path)),
                ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                ("kind", JsonValue::from("link")),
                (
                    "detail",
                    JsonValue::from(format!(
                        "the rehearsal could not exercise this link effect ({reason}); the platform, not the store, stopped the check"
                    )),
                ),
            ]);
        }
        _ => {
            // NotAttempted follows a Failed the rehearsal already refused
            // on; anything else here means the materializer changed without
            // teaching this read-back — the honest answer is cannot-tell.
            return row(&[
                ("path", JsonValue::from(path)),
                ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                ("kind", JsonValue::from("link")),
                (
                    "detail",
                    JsonValue::from("the link outcome was not recorded, so it cannot be checked"),
                ),
            ]);
        }
    }
    #[cfg(not(windows))]
    match root.symlink_target(path) {
        Ok(Some(actual)) => link_target_verdict(path, claimed, &actual),
        Ok(None) => link_missing(path),
        Err(error) => link_cannot_tell(path, &readback_code(&error)),
    }
    #[cfg(windows)]
    prove_link_windows(root, path, claimed)
}

fn link_target_verdict(path: &str, claimed: &str, actual: &str) -> JsonValue {
    if actual == claimed {
        row(&[
            ("path", JsonValue::from(path)),
            ("state", JsonValue::from(ENTRY_MATCHED)),
            ("kind", JsonValue::from("link")),
        ])
    } else {
        row(&[
            ("path", JsonValue::from(path)),
            ("state", JsonValue::from(ENTRY_WRONG_BYTES)),
            ("kind", JsonValue::from("link")),
            ("expected", JsonValue::from(claimed)),
            ("actual", JsonValue::from(actual)),
            (
                "detail",
                JsonValue::from("the restored link points somewhere else"),
            ),
        ])
    }
}

fn link_missing(path: &str) -> JsonValue {
    row(&[
        ("path", JsonValue::from(path)),
        ("state", JsonValue::from(ENTRY_MISSING)),
        ("kind", JsonValue::from("link")),
        (
            "detail",
            JsonValue::from("the restore did not produce this link"),
        ),
    ])
}

fn link_cannot_tell(path: &str, code: &str) -> JsonValue {
    row(&[
        ("path", JsonValue::from(path)),
        ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
        ("kind", JsonValue::from("link")),
        (
            "detail",
            JsonValue::from(format!("{code} reading the restored link")),
        ),
    ])
}

/// On Windows `WinDir::read_link` is not implemented yet (HAZARDS W10):
/// confirm existence and kind through the held handle first, then read the
/// link target from the handle's own resolved path (`held_path`).
#[cfg(windows)]
fn prove_link_windows(root: &PlatformRootedDir, path: &str, claimed: &str) -> JsonValue {
    match root.metadata(path) {
        Ok(None) => return link_missing(path),
        Ok(Some(meta)) if meta.kind != checkpoint_fs::EntryKind::Symlink => {
            return link_cannot_tell(path, "EINVAL");
        }
        Ok(Some(_)) => {}
        Err(error) => return link_cannot_tell(path, &readback_code(&error)),
    }
    let mut full = match root.held_path() {
        Ok(Some(base)) => base,
        Ok(None) => {
            return link_cannot_tell(path, checkpoint_fs::error::link_unsupported(path).code)
        }
        Err(error) => return link_cannot_tell(path, &readback_code(&error)),
    };
    for component in path.split('/') {
        full.push(component);
    }
    match std::fs::read_link(&full) {
        Ok(actual) => link_target_verdict(path, claimed, &actual.to_string_lossy()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => link_missing(path),
        Err(error) => link_cannot_tell(path, &checkpoint_format::os_code(&error)),
    }
}

/// A mode this platform cannot observe is not a mode that matched
/// The mode verdict never
/// changes the entry's state.
pub(super) fn mode_verdict(
    entry_mode: Option<u32>,
    observed_mode: Option<u32>,
    mode_observable: bool,
) -> Vec<(&'static str, JsonValue)> {
    let Some(entry_mode) = entry_mode else {
        return vec![("mode", JsonValue::from("unclaimed"))];
    };
    if !mode_observable {
        return vec![("mode", JsonValue::from("unenforceable"))];
    }
    let actual = observed_mode.unwrap_or(0);
    if actual == (entry_mode & MODE_MASK) {
        vec![("mode", JsonValue::from("matched"))]
    } else {
        vec![
            ("mode", JsonValue::from("differs")),
            ("mode_expected", JsonValue::Int(entry_mode as i64)),
            ("mode_actual", JsonValue::Int(actual as i64)),
        ]
    }
}

/// The errno spelling a plain read-back would have carried for this
/// error. `CheckpointError::io` already puts the spelling in `code`; the
/// handle layer's typed refusals map onto the errno the equivalent
/// `lstat`/`open` would have hit (the same mapping verify makes for a
/// directory at an object path).
pub(super) fn readback_code(error: &CheckpointError) -> String {
    if error.code == "fs/type-mismatch" {
        return match error.detail.get("actual").and_then(JsonValue::as_str) {
            Some("directory") => "EISDIR".to_string(),
            Some("non-directory component") => "ENOTDIR".to_string(),
            _ => error.code.to_string(),
        };
    }
    error.code.to_string()
}

/// `hash.slice(0, 12)` — UTF-16 unit slicing; hashes are ASCII, and an
/// absent claim is ECMAScript `String(undefined)`.
pub(super) fn slice12(hash: Option<&str>) -> String {
    match hash {
        Some(hash) => hash.chars().take(12).collect(),
        None => "undefined".to_string(),
    }
}

/// One read-back row from (key, value) pairs in ECMAScript insertion order.
pub(super) fn row(fields: &[(&'static str, JsonValue)]) -> JsonValue {
    let mut object = JsonObject::new();
    for (key, value) in fields {
        object.set(*key, value.clone());
    }
    JsonValue::Object(object)
}

/// The worst-per-entry tally, keys in the pinned order.
pub(super) fn tally(rows: &[JsonValue]) -> JsonValue {
    let mut matched = 0i64;
    let mut wrong_bytes = 0i64;
    let mut missing = 0i64;
    let mut cannot_tell = 0i64;
    for row in rows {
        match row
            .as_object()
            .and_then(|row| row.get("state"))
            .and_then(JsonValue::as_str)
        {
            Some(ENTRY_MATCHED) => matched += 1,
            Some(ENTRY_WRONG_BYTES) => wrong_bytes += 1,
            Some(ENTRY_MISSING) => missing += 1,
            _ => cannot_tell += 1,
        }
    }
    JsonValue::Object(JsonObject::from([
        (ENTRY_MATCHED, JsonValue::Int(matched)),
        (ENTRY_WRONG_BYTES, JsonValue::Int(wrong_bytes)),
        (ENTRY_MISSING, JsonValue::Int(missing)),
        (ENTRY_CANNOT_TELL, JsonValue::Int(cannot_tell)),
    ]))
}

pub(super) fn count_of(counts: &JsonValue, key: &str) -> i64 {
    counts
        .as_object()
        .and_then(|counts| counts.get(key))
        .and_then(JsonValue::as_int)
        .unwrap_or(0)
}
