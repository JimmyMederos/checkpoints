//! The recovery loop:
//! resolve the ref, open the files lane's manifest, and bring back every
//! entry that CAN come back, counting every one that cannot.
//!
//! Per-entry failure isolation is the central law: a blob that is missing
//! or fails its content-address check costs
//! exactly that entry (named by PATH, with both hashes), and a symlink that
//! cannot be created is COUNTED with the Windows hint message (never a
//! silent `.catch(() => {})`).
//! Manifest-shape violations, by contrast, propagate like an
//! uncaught `TypeError`s (exit 1, no receipt).

use std::path::Path;
use std::rc::Rc;

use checkpoint_format::{parse_json_bytes, ErrorKind, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::{validate_rel_path, ByteBudget, PlatformRootedDir, PublishOptions};

use crate::receipt::{render_receipt, BadEntry, Receipt};
use crate::store::{find_record, js_display, StoreRoot};
use crate::{slice12, RecoverError};

#[cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
mod linked_bundle;
#[cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
pub use linked_bundle::recover_linked_bundle;

// Unit tests can force a namespace swap after acquiring the output handle,
// before the first entry effect. The callback is thread-local and one-shot;
// production builds expose no hook or additional execution path.
#[cfg(test)]
thread_local! {
    static AFTER_OUT_ACQUIRED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// What a recovery run produced: the receipt, its exact stdout rendering,
/// and the process exit code (`bad` non-empty → 1).
#[derive(Debug, Clone)]
pub struct Outcome {
    pub receipt: Receipt,
    pub receipt_json: String,
    pub exit_code: i32,
}

/// The Windows-hint failure message the script counts for a link that could
/// not be created — byte-exact, because the parity
/// harness byte-compares receipts over a real EEXIST obstruction.
fn link_failure_message(code_or_message: &str) -> String {
    format!(
        "could not create the symlink ({code_or_message}) — on Windows this needs Developer Mode or an elevated shell"
    )
}

/// `error.code ?? error.message` for a `CheckpointError`: raw OS failures
/// carry the errno spelling as their code (which is exactly where callers
/// read it); typed refusals degrade to their full display text
/// (non-contractual).
fn code_or_message(err: &checkpoint_format::CheckpointError) -> String {
    match err.kind {
        ErrorKind::Io => err.code.to_string(),
        _ => err.to_string(),
    }
}

/// The whole recovery: discover records, resolve `reference`, walk the
/// files-lane manifest, and write into `out` unless `verify_only` (or no
/// `out` — the script then only counts, receipt `out: null`).
///
/// The store is acquired ONCE under rooted filesystem authority and every
/// store-side read goes through that handle, bounded by the operator budget
/// `policy` (the contract-compatible safety correction classified in
/// `store.rs`). The `--out` side is contained (C5) AND continuously
/// acquired: one shared helper binds the final component by handle
/// with no-follow, refuses an output that IS or is BENEATH the source store
/// by handle identity, and — when the store sits beneath `out` — registers
/// the store's identity as FORBIDDEN on the output handle, so every
/// effect's own walk refuses the store's inode under ANY name, mid-run
/// renames included. The output directory is
/// created exclusively: an existing output path is refused, and every
/// file publication uses atomic no-replace semantics. Modes are stripped
/// of setuid/setgid unless the operator armed
/// `--allow-privileged-modes`.
#[allow(clippy::too_many_arguments)]
pub fn recover(
    store: &Path,
    reference: &str,
    out: Option<&Path>,
    verify_only: bool,
    policy: &BudgetPolicy,
    allow_privileged_modes: bool,
) -> Result<Outcome, RecoverError> {
    recover_inner(
        store,
        reference,
        out,
        verify_only,
        policy,
        allow_privileged_modes,
        false,
    )
}

/// Explicit independent reader for version 1 linked directory archives.
/// Ordinary recovery remains unchanged. Privileged modes are always stripped.
#[cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
pub fn recover_linked_archive(
    store: &Path,
    reference: &str,
    out: &Path,
    policy: &BudgetPolicy,
) -> Result<Outcome, RecoverError> {
    recover_inner(store, reference, Some(out), false, policy, false, true)
}

#[allow(clippy::too_many_arguments)]
fn recover_inner(
    store: &Path,
    reference: &str,
    out: Option<&Path>,
    verify_only: bool,
    policy: &BudgetPolicy,
    allow_privileged_modes: bool,
    linked_archive: bool,
) -> Result<Outcome, RecoverError> {
    #[cfg(not(all(feature = "linked-archive-prototype", target_os = "linux")))]
    if linked_archive {
        return Err(RecoverError::new("linked archive recovery is unavailable"));
    }
    let store_root = StoreRoot::open(store)?;
    let rows = store_root.list_records(policy)?;
    let found = find_record(&rows, reference)?;
    let record = &found.record;

    let lanes = record.get("lanes").and_then(JsonValue::as_object);
    let files_lane = lanes
        .and_then(|lanes| lanes.get("files"))
        .and_then(JsonValue::as_object);
    let Some(files_lane) = files_lane else {
        // `checkpoint <id12> has no files lane (it carries: <lanes or 'nothing'>)`
        let carried = lanes
            .map(|lanes| lanes.keys().collect::<Vec<_>>().join(", "))
            .filter(|joined| !joined.is_empty())
            .unwrap_or_else(|| "nothing".to_string());
        return Err(RecoverError::new(format!(
            "checkpoint {} has no files lane (it carries: {carried})",
            slice12(&found.id)
        )));
    };

    // A lane entry without a string manifest_hash is a format violation
    // (the original script met it as an uncaught `undefined.slice`
    // TypeError: exit 1, no receipt). The missing-key message is kept
    // byte-exact; a non-string hash gets a typed message (format-locked:
    // minted lane entries always carry the hash string).
    let manifest_hash = match files_lane.get("manifest_hash") {
        None => {
            return Err(RecoverError::new(
                "recover/bad-lane-entry: the files lane entry has no manifest_hash",
            ))
        }
        Some(value) => value.as_str().ok_or_else(|| {
            RecoverError::new("recover/bad-lane-entry: files lane manifest_hash is not a string")
        })?,
    };

    // The manifest blob read is NOT per-entry isolated in the script: a
    // missing/corrupt manifest blob propagates (exit 1, no receipt).
    let manifest_bytes = store_root.read_manifest(policy, manifest_hash)?;
    // CLASSIFICATION (contract-compatible correction): a permissive
    // `JSON.parse(Buffer.toString("utf8"))` lossy-decodes invalid UTF-8 and
    // accepts floats/lone surrogates; the restricted-value-model parser
    // refuses those. No minted manifest contains them. Same exit path as a
    // `SyntaxError` for genuinely malformed bytes: exit 1, no receipt.
    let manifest =
        parse_json_bytes(&manifest_bytes).map_err(|err| RecoverError::new(err.to_string()))?;
    let payload = manifest
        .as_object()
        .and_then(|manifest| manifest.get("payload"))
        .and_then(JsonValue::as_object);
    let Some(payload) = payload else {
        // `manifest.payload.entries` with no usable payload: an uncaught
        // TypeError in the original script. The message is kept byte-exact
        // for the absent case.
        return Err(RecoverError::new(
            "Cannot read properties of undefined (reading 'entries')",
        ));
    };
    let entries = match payload.get("entries") {
        // ECMAScript `for (const entry of undefined)`: uncaught TypeError, mirrored.
        None => return Err(RecoverError::new("undefined is not iterable")),
        Some(JsonValue::Array(entries)) => entries,
        // Format-locked away (entries is always an array); typed, same exit path.
        Some(_) => {
            return Err(RecoverError::new(
                "recover/bad-manifest: payload.entries is not an array",
            ))
        }
    };

    #[cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
    let archive = linked_archive
        .then(|| linked_archive::Archive::parse(payload))
        .transpose()?;

    let mut files: u64 = 0;
    let mut links: u64 = 0;
    let mut bytes: u64 = 0;
    let mut bad: Vec<BadEntry> = Vec::new();
    // The strip counter only ever moves on mode-observable platforms
    // (`cfg(not(windows))` governs the mode arm below); on Windows the
    // count is a constant zero in the receipt.
    #[cfg(not(windows))]
    let mut privileged_modes_stripped: u64 = 0;
    #[cfg(windows)]
    let privileged_modes_stripped: u64 = 0;

    // Ordinary recovery reserves a fresh output before any entry effect,
    // including an empty manifest. Verification never acquires an output.
    // Failed runs retain their partial output for inspection; retry with a
    // new destination rather than deleting or replacing existing data.
    let writing = out.is_some() && !verify_only;
    let mut out_authority: Option<Rc<OutAuthority>> = if writing && !linked_archive {
        Some(Rc::new(acquire_out_authority(
            out.expect("writing implies out"),
            store_root.handle(),
        )?))
    } else {
        None
    };
    let mut deferred_links: Vec<(&str, Vec<String>, &checkpoint_format::JsonObject)> = Vec::new();

    #[cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
    if let Some(archive) = &archive {
        let root = linked_archive::acquire_output(
            out.expect("linked archive requires out"),
            store_root.handle(),
        )?;
        archive.create_directories(&root)?;
        out_authority = Some(Rc::new(OutAuthority { root }));
    }
    let mut linked_actual_bytes = 0u64;

    #[cfg(test)]
    if out_authority.is_some() {
        AFTER_OUT_ACQUIRED.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
    }

    for entry in entries {
        let Some(entry) = entry.as_object() else {
            // Format-locked away (entries are objects); the original met this as
            // a property read on a primitive. Typed, same exit path.
            return Err(RecoverError::new(
                "recover/bad-manifest: a manifest entry is not an object",
            ));
        };
        let entry_path = entry.get("path").and_then(JsonValue::as_str);

        if entry.get("kind").and_then(JsonValue::as_str) == Some("link") {
            // A link is COUNTED even in verify-only / out-less runs.
            links += 1;
            if !writing {
                continue;
            }
            let entry_path = usable_path(entry_path)?;
            // CONTAINMENT CORRECTION (contract-compatible, C5): a plain
            // `path.join(out, entry.path)` lets `..`
            // escape the output root; this crate refuses the escaping path
            // typed via `checkpoint-fs` validation and counts it per-entry
            // (the recovery law: one bad entry must not cost the rest).
            let components = match validate_rel_path(entry_path) {
                Ok(components) => components,
                Err(err) => {
                    bad.push(BadEntry {
                        path: entry_path.to_string(),
                        error: err.to_string(),
                    });
                    continue;
                }
            };
            // LINKS LAST: placing a link here would let a later file entry
            // beneath the same path (`a` link, `a/b` file) fail its no-follow
            // write and abort the whole recovery. Validation stays per-entry
            // above; the effect is deferred until every file is down.
            deferred_links.push((entry_path, components, entry));
            continue;
        }

        // File entry. A missing/non-string hash is a format violation the
        // original met as `undefined.slice` — uncaught. Same handling as the lane
        // entry's manifest_hash above.
        let hash = match entry.get("hash") {
            None => {
                return Err(RecoverError::new(
                    "recover/bad-manifest: a manifest entry has no hash",
                ))
            }
            Some(value) => value.as_str().ok_or_else(|| {
                RecoverError::new("recover/bad-manifest: an entry hash is not a string")
            })?,
        };
        let path_for_bad = entry_path.unwrap_or("undefined").to_string();
        let read = if linked_archive {
            store_root.read_blob_budget(
                hash,
                ByteBudget::custom(
                    "linked-archive-content",
                    (16 * 1024 * 1024).min(128 * 1024 * 1024 - linked_actual_bytes),
                ),
            )
        } else {
            store_root.read_blob(policy, hash)
        };
        let content = match read {
            Ok(content) => content,
            // HANDLER parity: missing or corrupt bytes cost exactly this one
            // entry, named by path; the rest of the checkpoint still comes back.
            Err(err) => {
                bad.push(BadEntry {
                    path: path_for_bad,
                    error: err.message,
                });
                continue;
            }
        };
        if linked_archive {
            linked_actual_bytes += content.len() as u64;
            if entry.get("size").and_then(JsonValue::as_int) != Some(content.len() as i64) {
                bad.push(BadEntry {
                    path: path_for_bad,
                    error: "recover/linked-archive-invalid: actual content size differs".into(),
                });
                continue;
            }
        }
        // A size mismatch is RECORDED but the file is still counted and
        // written: the bytes are what the address says
        // they are, and the manifest's claim is what's wrong.
        let size_field = entry.get("size");
        if size_field.and_then(JsonValue::as_int) != Some(content.len() as i64) {
            bad.push(BadEntry {
                path: path_for_bad.clone(),
                error: format!(
                    "size {} != manifest {}",
                    content.len(),
                    js_display(size_field)
                ),
            });
        }
        files += 1;
        bytes += content.len() as u64;

        if writing {
            let entry_path = usable_path(entry_path)?;
            // The same containment correction as the link arm, per-entry.
            // The components themselves are not needed here — the write's
            // own walk re-validates and the forbidden-identity enforcement
            // needs no name-derived prefix — but the VALIDATION must stay
            // per-entry counted.
            let _components = match validate_rel_path(entry_path) {
                Ok(components) => components,
                Err(err) => {
                    bad.push(BadEntry {
                        path: entry_path.to_string(),
                        error: err.to_string(),
                    });
                    continue;
                }
            };
            let out = out.expect("writing implies out");
            let authority = ensure_out_authority(out, store_root.handle(), &mut out_authority)?;
            // The mode is computed BEFORE the write so it can be applied to
            // the staging inode pre-publish (A-F1, below).
            // `entry.mode !== undefined && process.platform !== "win32"`.
            // MODE_MASK (0o7777) is applied inside checkpoint-fs — a
            // contract-compatible hardening for hand-crafted manifests; minted
            // modes never carry bits outside the mask.
            #[cfg(not(windows))]
            let applied_mode: Option<u32> = match entry.get("mode") {
                Some(mode_value) => {
                    let mode = mode_value
                        .as_int()
                        .and_then(|mode| u32::try_from(mode).ok())
                        .ok_or_else(|| {
                            RecoverError::new(
                                "recover/bad-manifest: an entry mode is not a non-negative integer",
                            )
                        })?;
                    // (contract-compatible safety correction): setuid and
                    // setgid bits are STRIPPED by default — a recovered tree must
                    // not hand the operator privileged executables from a store
                    // they did not mint. Sticky (0o1000) stays. The separately
                    // armed `--allow-privileged-modes` restores exactly, and the
                    // receipt records both the strip count and the armed flag.
                    if !allow_privileged_modes && mode & 0o6000 != 0 {
                        privileged_modes_stripped += 1;
                    }
                    Some(if allow_privileged_modes {
                        mode
                    } else {
                        mode & !0o6000
                    })
                }
                None => None,
            };
            #[cfg(windows)]
            let applied_mode: Option<u32> = None;
            // Publish the already-moded staging inode with an atomic
            // no-replace rename. Reserving a fresh output is not enough:
            // a concurrent writer (or a duplicate manifest path) can claim
            // a leaf after acquisition. No existing name may be replaced.
            let published = authority.root.durable_write_noreplace(
                entry_path,
                &content,
                applied_mode,
                PublishOptions::ATOMIC_ONLY,
            );
            if let Err(err) = published {
                // `fs/type-mismatch` is a manifest whose own paths collide
                // (a file where another entry needs a directory): the one
                // hostile entry is counted, the rest still comes back.
                if err.code == "fs/forbidden-identity"
                    || err.code == "fs/type-mismatch"
                    || err.code == "EEXIST"
                    || err.code == "ENOTEMPTY"
                {
                    bad.push(BadEntry {
                        path: entry_path.to_string(),
                        error: err.to_string(),
                    });
                    continue;
                }
                return Err(RecoverError::new(err.to_string()));
            }
        }
    }

    // Links after every file write (see the link arm): their targets, when
    // they name recovered files or directories, now exist, and a link can
    // never occupy a path a file entry needed as a directory.
    for (entry_path, components, entry) in deferred_links {
        let link_result = place_link(
            out.expect("writing implies out"),
            store_root.handle(),
            &mut out_authority,
            &components,
            entry,
        );
        if let Err(message) = link_result {
            bad.push(BadEntry {
                path: entry_path.to_string(),
                error: message,
            });
        }
    }

    #[cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
    if let Some(archive) = &archive {
        let authority = out_authority.as_ref().expect("linked output acquired");
        privileged_modes_stripped += archive.apply_modes(&authority.root)?;
    }

    let checkpoint = match record.get("short_serial") {
        Some(JsonValue::Str(serial)) => serial.clone(),
        // `short_serial ?? id.slice(0, 12)` — null falls through like absent.
        None | Some(JsonValue::Null) => slice12(&found.id).to_string(),
        // Format-locked away (serials are strings); rendered ECMAScript-style.
        Some(other) => js_display(Some(other)),
    };
    // Receipt visibility: an ARMED operator override
    // for an operation-wide walk role is recorded on the receipt
    // (conditional member — absent on honest runs, so
    // the honest-run byte stream is untouched).
    let budget_overrides: Vec<(String, u64)> = [
        ByteBudget::WALK_DIRS,
        ByteBudget::WALK_ENTRIES,
        ByteBudget::WALK_RECORDS,
        ByteBudget::WALK_RECORD_BYTES,
    ]
    .into_iter()
    .filter_map(|default| {
        let applied = policy.apply(default);
        (applied.bytes != default.bytes).then_some((default.role.to_string(), applied.bytes))
    })
    .collect();
    let receipt = Receipt {
        checkpoint,
        id: found.id.clone(),
        captured_at: payload.get("captured_at").cloned(),
        entries: entries.len(),
        files,
        links,
        bytes,
        bad,
        privileged_modes_stripped,
        privileged_modes_allowed: allow_privileged_modes,
        budget_overrides,
        out: if writing {
            out.map(|out| out.display().to_string())
        } else {
            None
        },
    };
    let exit_code = if receipt.bad.is_empty() { 0 } else { 1 };
    let receipt_json = render_receipt(&receipt);
    #[cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
    let receipt_json = if let Some(archive) = &archive {
        let mut value = parse_json_bytes(receipt_json.as_bytes())
            .map_err(|e| RecoverError::new(e.to_string()))?
            .into_object()
            .expect("receipt object");
        value.set("linked_archive_version", JsonValue::Int(1));
        value.set(
            "directories",
            JsonValue::Int(archive.directory_count() as i64),
        );
        checkpoint_format::canonicalize(&JsonValue::Object(value))
            .map_err(|e| RecoverError::new(e.to_string()))?
    } else {
        receipt_json
    };

    Ok(Outcome {
        receipt,
        receipt_json,
        exit_code,
    })
}

/// `entry.path` when it must be usable — the script reads it only on the
/// write/error paths, so verify-only over a pathless entry still succeeds. A
/// missing/non-string path on a USED path is a format violation (the original
/// met it as a path.join TypeError); typed here, same exit path (format-locked:
/// minted entries always carry a string path).
fn usable_path(entry_path: Option<&str>) -> Result<&str, RecoverError> {
    entry_path
        .ok_or_else(|| RecoverError::new("recover/bad-manifest: an entry path is not a string"))
}

/// The `--out` authority (contract-compatible safety correction):
/// the rooted output handle, bound to the FINAL component of `out` by
/// no-follow open so the authority pins the witnessed inode — replacing the
/// out NAME after acquisition cannot redirect a single write, and a symlink
/// AT the final component fails typed instead of being followed (the
/// demanded behavior change over `create_dir_all` + a following open).
/// The source store's identity is registered FORBIDDEN on the handle
/// every effect's own component walk
/// re-witnesses each opened directory and refuses the moment it ENTERS the
/// store's inode — by identity, not by any name-derived prefix, so a
/// mid-recovery rename of the store beneath `out` is caught wherever it
/// sits.
struct OutAuthority {
    root: PlatformRootedDir,
}

/// Reuse the one output authority for every file and link effect.
fn ensure_out_authority<'a>(
    out: &Path,
    store_root: &PlatformRootedDir,
    slot: &'a mut Option<Rc<OutAuthority>>,
) -> Result<&'a OutAuthority, RecoverError> {
    if slot.is_none() {
        *slot = Some(Rc::new(acquire_out_authority(out, store_root)?));
    }
    Ok(slot.as_ref().expect("just acquired").as_ref())
}

/// Walk from the filesystem root, binding every parent component no-follow
/// (symlinked parent spellings refuse), creating missing parents
/// through held handles. Refuse descent into the source store by identity.
/// Claim the final output name with exclusive directory creation: any
/// existing final name refuses, including an empty directory. The claim is
/// atomic with respect to other creators; no exists-check authorizes it.
/// The source-store identity remains forbidden during every later effect
/// to catch store renames beneath the output root.
fn acquire_out_authority(
    out: &Path,
    store_root: &PlatformRootedDir,
) -> Result<OutAuthority, RecoverError> {
    use std::path::Component;

    let display = out.display().to_string();
    let absolute = if out.is_absolute() {
        out.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| RecoverError::new(err.to_string()))?
            .join(out)
    };
    // Normalize the API's relative paths just as the CLI does. Walk from the
    // filesystem root rather than opening the deepest existing parent:
    // otherwise an existing parent BELOW the source store could skip the
    // ancestry identity check. Every normal component is bound no-follow.
    let mut normalized = std::path::PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    let mut anchor = std::path::PathBuf::new();
    let mut components = Vec::new();
    for component in normalized.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => anchor.push(component.as_os_str()),
            Component::Normal(name) => {
                let name = name.to_str().ok_or_else(|| {
                    RecoverError::new(
                        "recover/out-invalid: output path components must be valid UTF-8",
                    )
                })?;
                components.push(name.to_owned());
            }
            _ => unreachable!("normalized absolute output"),
        }
    }
    if components.is_empty() {
        return Err(RecoverError::new(format!(
            "recover/out-unnamed: output directory {display} has no final component"
        )));
    }
    let store_id = store_root.identity();
    let mut cur =
        PlatformRootedDir::open(&anchor).map_err(|err| RecoverError::new(err.to_string()))?;
    let last_index = components.len() - 1;
    for (index, comp) in components.iter().enumerate() {
        if cur.identity() == store_id {
            // We are AT the store's inode with components still to descend
            // or create — refuse before touching anything beneath it.
            return Err(out_inside_store(&display));
        }
        if index == last_index {
            // This read only preserves the specific store-identity diagnostic;
            // exclusive creation below, never this observation, decides whether
            // we own a fresh output name.
            if let Ok(child) = cur.open_child_root(comp) {
                if child.identity() == store_id {
                    return Err(out_is_store(&display));
                }
            }
            cur = cur.create_child_root_exclusive(comp).map_err(|err| {
                if err.code == "EEXIST" || err.code == "ENOTEMPTY" {
                    RecoverError::new(format!(
                        "recover/out-exists: output directory {display} already exists; choose a fresh output path"
                    ))
                } else {
                    RecoverError::new(err.to_string())
                }
            })?;
            if cur.identity() == store_id {
                return Err(out_is_store(&display));
            }
            break;
        }
        match cur.open_child_root(comp) {
            Ok(child) => {
                if child.identity() == store_id {
                    return Err(out_inside_store(&display));
                }
                cur = child;
            }
            Err(err) if err.kind == ErrorKind::Io && err.code == "ENOENT" => {
                // Missing intermediate: create handle-relative, then bind
                // by handle — a symlink
                // swapped in between fails no-follow, typed.
                cur.ensure_dir_all(comp)
                    .map_err(|err| RecoverError::new(err.to_string()))?;
                cur = cur
                    .open_child_root(comp)
                    .map_err(|err| RecoverError::new(err.to_string()))?;
            }
            // A symlink (or non-directory) at a component — the final one
            // included — is a typed refusal, never followed.
            Err(err) => return Err(RecoverError::new(err.to_string())),
        }
    }
    // The bound handle must never act THROUGH the source store's inode,
    // wherever a rename may move it mid-recovery: register the identity as
    // forbidden. Enforcement now lives in every effect's own component walk
    // (checkpoint-fs) — there is no name-derived prefix to
    // confirm or to go stale.
    cur.forbid_identity(store_id);
    Ok(OutAuthority { root: cur })
}

fn out_is_store(display: &str) -> RecoverError {
    RecoverError::new(format!(
        "recover/out-is-store: the output directory {display} IS the source store"
    ))
}

fn out_inside_store(display: &str) -> RecoverError {
    RecoverError::new(format!(
        "recover/out-inside-store: the output directory {display} is inside the source store"
    ))
}

/// A spelling-independent form of `path` (F1): canonicalize the deepest
/// EXISTING ancestor — `std::fs::canonicalize` resolves every symlink alias
/// on the way down — then append the not-yet-created remainder (lexical
/// components only; a missing tail cannot contain a symlink). This serves
/// the CLI's string-level EARLY refusal (usage class, exit 2) so a
/// symlink-aliased `--out`/`--store` cannot slip it; the authoritative
/// layers are the acquired-handle identity checks in
/// [`acquire_out_authority`] and the forbidden-identity walk enforcement
/// registered there — neither consults path strings at all.
pub(crate) fn canonical_spelling(path: &Path) -> std::path::PathBuf {
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut anchor = path.to_path_buf();
    // `exists` follows symlinks — an observation only, choosing how much of
    // the path the kernel can resolve for us.
    while !anchor.exists() {
        let Some(name) = anchor.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        anchor = anchor
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| std::path::PathBuf::from("/"));
    }
    let mut resolved = std::fs::canonicalize(&anchor).unwrap_or(anchor);
    for component in missing.iter().rev() {
        resolved.push(component);
    }
    resolved
}

/// Place one symlink under the output root, inside the per-entry counted
/// region (the script wraps BOTH the parent `mkdir -p` and the `symlink()`
/// in the counted try). All failures become the Windows-hint message with
/// `error.code ?? error.message`.
///
/// The final creation syscall refuses any occupied name atomically; a
/// separate lstat check cannot authorize an unlink-for-replace operation.
fn place_link(
    out: &Path,
    store_root: &PlatformRootedDir,
    out_authority: &mut Option<Rc<OutAuthority>>,
    components: &[String],
    entry: &checkpoint_format::JsonObject,
) -> Result<(), String> {
    let target = entry
        .get("target")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            // `symlink(undefined, …)` → TypeError, but the catch
            // counts ANY error from the try, so this too is a counted failure;
            // `Received undefined` is the message body.
            link_failure_message(
                "The \"target\" argument must be of type string. Received undefined",
            )
        })?;
    let rel = components.join("/");
    // The counted region yields `error.code ?? error.message`: errno
    // spellings for OS failures, full text for typed refusals.
    let counted: Result<(), String> = (|| {
        let authority =
            ensure_out_authority(out, store_root, out_authority).map_err(|err| err.message)?;
        // Store-subtree protection needs NO string check
        // here: the forbidden-identity enforcement lives in the walks these
        // very calls perform, and a typed refusal joins every other counted
        // failure below.
        let root = &authority.root;
        if components.len() > 1 {
            root.ensure_dir_all(&components[..components.len() - 1].join("/"))
                .map_err(|err| code_or_message(&err))?;
        }
        root.create_symlink_noreplace(&rel, target)
            .map_err(|err| code_or_message(&err))?;
        Ok(())
    })();
    counted.map_err(|code_or_msg| link_failure_message(&code_or_msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_swap_after_output_acquisition_keeps_full_recovery_on_the_acquired_root() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::Arc;

        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "ckpt-recover-acquired-root-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        std::fs::create_dir(&fixture.0).unwrap();
        let store = fixture.0.join("store");
        let put_blob = |bytes: &[u8]| {
            let hash = checkpoint_format::sha256_hex(bytes);
            let path = store.join("objects").join(&hash[..2]).join(&hash);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
            hash
        };
        let content = put_blob(b"recovered content");
        let manifest = put_blob(format!(
            r#"{{"payload":{{"entries":[{{"path":"saved","kind":"file","size":17,"hash":"{content}"}},{{"path":"latest","kind":"link","target":"saved"}}]}}}}"#
        ).as_bytes());
        let id = "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff6666aaaa1111bbbb2222";
        let record = store.join("records/aa").join(format!("{id}.json"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(
            record,
            format!(
                r#"{{"schema_version":1,"lanes":{{"files":{{"manifest_hash":"{manifest}"}}}}}}"#
            ),
        )
        .unwrap();
        let out = fixture.0.join("output");
        let parked = fixture.0.join("acquired-output");
        let outside = fixture.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("saved"), b"outside sentinel").unwrap();
        let swapped = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&swapped);
        let (out_c, parked_c, outside_c) = (out.clone(), parked.clone(), outside.clone());
        AFTER_OUT_ACQUIRED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                assert!(out_c.is_dir(), "recovery must have acquired the fresh root");
                assert!(std::fs::read_dir(&out_c).unwrap().next().is_none());
                std::fs::rename(&out_c, &parked_c).unwrap();
                symlink(&outside_c, &out_c).unwrap();
                reached.store(true, Ordering::Relaxed);
            }));
        });
        let result = recover(&store, id, Some(&out), false, &BudgetPolicy::new(), false);
        assert!(
            swapped.load(Ordering::Relaxed),
            "the post-acquisition swap must fire"
        );
        let result = result.expect("recovery must finish through its held output handle");
        assert_eq!(result.exit_code, 0, "{:?}", result.receipt);
        assert!(result.receipt.bad.is_empty());
        assert_eq!(result.receipt.files, 1);
        assert_eq!(result.receipt.links, 1);
        assert_eq!(
            std::fs::read(parked.join("saved")).unwrap(),
            b"recovered content"
        );
        assert_eq!(
            std::fs::read_link(parked.join("latest")).unwrap(),
            Path::new("saved")
        );
        assert_eq!(
            std::fs::read(outside.join("saved")).unwrap(),
            b"outside sentinel"
        );
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
        assert!(std::fs::symlink_metadata(&out)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn link_failure_message_is_byte_exact() {
        assert_eq!(
            link_failure_message("EEXIST"),
            "could not create the symlink (EEXIST) — on Windows this needs Developer Mode or an elevated shell"
        );
    }
}

#[cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
mod linked_archive;
