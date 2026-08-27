use super::*;
struct ReadBack {
    rows: Vec<JsonValue>,
    files: u64,
    links: u64,
    bytes: u64,
}

/// READ THE DISK. Not the materializer's report — that is the claim being
/// tested. Every manifest entry is re-read from the scratch and re-hashed
/// here, so the verdict comes from the bytes that landed. `accounts` is the
/// materializer's per-path account, consulted ONLY to name an effect the
/// rehearsal could not exercise (an `Unsupported` outcome) instead of
/// guessing at the disk.
fn read_back(
    manifest: &TreeManifest,
    target: &ResolvedTarget,
    accounts: &std::collections::HashMap<&str, &EntryOutcome>,
) -> Result<ReadBack, Error> {
    // A second handle over the same directory: the write authority is
    // consumed by the materializer, and read-back gets its own contained
    // root rather than reaching into private state.
    let root = PlatformRootedDir::open(&target.path).map_err(Error::Checkpoint)?;
    let mut rows = Vec::new();
    let mut files = 0u64;
    let mut links = 0u64;
    let mut bytes = 0u64;
    let mode_observable = !cfg!(windows);

    for entry in manifest.entries() {
        let ManifestEntry::File {
            path,
            hash,
            size,
            mode,
        } = entry
        else {
            // A link entry. `links` counts BEFORE the check, exactly as the
            // JS increments before `proveLink`.
            links += 1;
            let (path, claimed) = match entry {
                ManifestEntry::Link { path, target } => (path.as_str(), target.as_str()),
                ManifestEntry::File { .. } => unreachable!("the else of a File match"),
            };
            rows.push(prove_link(
                path,
                claimed,
                accounts.get(path).copied(),
                &target.path,
            ));
            continue;
        };

        // The JS lstat: absence is the entry NOT COMING BACK (the failure
        // this verb exists to catch); anything else is a question it could
        // not answer. Neither becomes a pass.
        match root.metadata(path) {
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
            Ok(Some(_)) => {}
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
        }

        // The mode half of the JS lstat (see the module docs for why this
        // one read leaves the handle layer). Done BEFORE the hash so a
        // vanished file lands exactly where the JS lstat failure lands.
        #[cfg(unix)]
        let mut observed_mode: Option<u32> = None;
        // Off-Unix the mode read answers nothing, so there is nothing to
        // assign: a constant None keeps the later verdict code uniform.
        #[cfg(not(unix))]
        let observed_mode: Option<u32> = None;
        if mode.is_some() && mode_observable {
            match std::fs::symlink_metadata(target.path.join(path)) {
                #[cfg(unix)]
                Ok(metadata) => {
                    use std::os::unix::fs::PermissionsExt;
                    observed_mode = Some(metadata.permissions().mode() & MODE_MASK);
                }
                // Mode observability is a POSIX affordance: off-Unix this
                // read answers nothing and the file counts as unenforceable
                // (same verdict checkpoint-fs carries for its mode legs).
                #[cfg(not(unix))]
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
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
                Err(error) => {
                    rows.push(row(&[
                        ("path", JsonValue::from(path.as_str())),
                        ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                        (
                            "detail",
                            JsonValue::from(format!(
                                "{} reading it back",
                                checkpoint_format::os_code(&error)
                            )),
                        ),
                    ]));
                    continue;
                }
            }
        }
        files += 1;

        // A file that landed and cannot be read is cannot-tell, never a
        // match. The only way to earn `matched` in this loop is for the
        // bytes to be read and to hash to the manifest's own address.
        let (hashed_bytes, hashed) = match root.hash_file_streaming(path, ByteBudget::FILES_CONTENT)
        {
            Ok(None) => {
                // Vanished between lstat and open: the JS `open()` ENOENT,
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
            // carries no hash claim (JS `undefined` is dropped by stringify).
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
    Ok(ReadBack {
        rows,
        files,
        links,
        bytes,
    })
}

/// `proveLink` (`prove-verb.mjs:316-338`): read the restored link back
/// WITHOUT following it and compare the target verbatim, as the manifest
/// stored it — a link that points somewhere else is a restored tree that
/// behaves differently from the captured one. The verdict comes from the
/// disk; the materializer's account is consulted first ONLY so an effect
/// the rehearsal could not exercise is named rather than guessed at.
fn prove_link(
    path: &str,
    claimed: &str,
    outcome: Option<&EntryOutcome>,
    scratch: &Path,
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
    // The JS `readlink(full)`: one bare read_link on the authority-owned
    // scratch path — the same justified exception as the mode lstat (module
    // docs). The entry path is C5-validated and the terminal component is
    // never followed (A5).
    match std::fs::read_link(scratch.join(path)) {
        Ok(actual) => {
            let actual = actual.to_string_lossy().into_owned();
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
                    ("actual", JsonValue::from(actual.as_str())),
                    (
                        "detail",
                        JsonValue::from("the restored link points somewhere else"),
                    ),
                ])
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => row(&[
            ("path", JsonValue::from(path)),
            ("state", JsonValue::from(ENTRY_MISSING)),
            ("kind", JsonValue::from("link")),
            (
                "detail",
                JsonValue::from("the restore did not produce this link"),
            ),
        ]),
        Err(error) => row(&[
            ("path", JsonValue::from(path)),
            ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
            ("kind", JsonValue::from("link")),
            (
                "detail",
                JsonValue::from(format!(
                    "{} reading the restored link",
                    checkpoint_format::os_code(&error)
                )),
            ),
        ]),
    }
}

/// A mode this platform cannot observe is not a mode that matched
/// (`modeVerdictFor`, `prove-verb.mjs:309-314`). The mode verdict never
/// changes the entry's state.
fn mode_verdict(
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

/// The Node errno spelling a JS read-back would have carried for this
/// error. `CheckpointError::io` already puts the spelling in `code`; the
/// handle layer's typed refusals map onto the errno the equivalent JS
/// `lstat`/`open` would have hit (the same mapping verify makes for a
/// directory at an object path).
fn readback_code(error: &CheckpointError) -> String {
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
/// absent claim is JS `String(undefined)`.
fn slice12(hash: Option<&str>) -> String {
    match hash {
        Some(hash) => hash.chars().take(12).collect(),
        None => "undefined".to_string(),
    }
}

/// One read-back row from (key, value) pairs in JS insertion order.
fn row(fields: &[(&'static str, JsonValue)]) -> JsonValue {
    let mut object = JsonObject::new();
    for (key, value) in fields {
        object.set(*key, value.clone());
    }
    JsonValue::Object(object)
}

/// The worst-per-entry tally (`prove-verb.mjs:387-391`), keys in JS order.
fn tally(rows: &[JsonValue]) -> JsonValue {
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

fn count_of(counts: &JsonValue, key: &str) -> i64 {
    counts
        .as_object()
        .and_then(|counts| counts.get(key))
        .and_then(JsonValue::as_int)
        .unwrap_or(0)
}

/// AND HOW DOES THIS DIFFER FROM WHAT I HAVE NOW (`compareTree`,
/// `prove-verb.mjs:365-385`): hash the live tree's copy of each entry. A
/// COUNT, not a diff — a file that cannot be read is counted apart from one
/// that differs, because "you have no such file" and "I could not look" are
/// not the same news about your tree. Links are not compared (the JS skips
/// them too).
///
/// The live tree is READ through a `RootedDir` like everything else. A
/// symlink at a manifest path is unreadable here where the JS follows it
/// and hashes the target (possibly outside the tree) — hardening per
/// FS-THREAT-MODEL C3, and only ever a count, never a verdict input.
