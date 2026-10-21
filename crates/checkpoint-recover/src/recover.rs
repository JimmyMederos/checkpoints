//! The recovery loop — a behavioral port of `recover.mjs:120-194`:
//! resolve the ref, open the files lane's manifest, and bring back every
//! entry that CAN come back, counting every one that cannot.
//!
//! Per-entry failure isolation is the script's central law and is kept
//! exactly: a blob that is missing or fails its content-address check costs
//! exactly that entry (named by PATH, with both hashes), and a symlink that
//! cannot be created is COUNTED with the Windows hint message — the fix the
//! audit adoption made over the original's silent `.catch(() => {})`.
//! Manifest-shape violations, by contrast, propagate like the script's
//! uncaught `TypeError`s (exit 1, no receipt).

use std::path::Path;
use std::rc::Rc;

use checkpoint_format::{parse_json_bytes, ErrorKind, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::{validate_rel_path, ByteBudget, PlatformRootedDir, PublishOptions};

use crate::receipt::{render_receipt, BadEntry, Receipt};
use crate::store::{find_record, js_display, StoreRoot};
use crate::{slice12, RecoverError};

/// What a recovery run produced: the receipt, its exact stdout rendering,
/// and the process exit code (`bad` non-empty → 1).
#[derive(Debug, Clone)]
pub struct Outcome {
    pub receipt: Receipt,
    pub receipt_json: String,
    pub exit_code: i32,
}

/// The Windows-hint failure message the script counts for a link that could
/// not be created (`recover.mjs:148`) — byte-exact, because the parity
/// harness byte-compares receipts over a real EEXIST obstruction.
fn link_failure_message(code_or_message: &str) -> String {
    format!(
        "could not create the symlink ({code_or_message}) — on Windows this needs Developer Mode or an elevated shell"
    )
}

/// `error.code ?? error.message` for a `CheckpointError`: raw OS failures
/// carry the Node errno spelling as their code (which is exactly where JS
/// callers read it); typed refusals degrade to their full display text
/// (the JS has no analog — classified non-contractual).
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
/// acquired (CL-18): one shared helper binds the final component by handle
/// with no-follow, refuses an output that IS or is BENEATH the source store
/// by handle identity, and — when the store sits beneath `out` — registers
/// the store's identity as FORBIDDEN on the output handle, so every
/// effect's own walk refuses the store's inode under ANY name, mid-run
/// renames included (CL-19). Manifest modes are
/// stripped of setuid/setgid unless the operator armed
/// `--allow-privileged-modes` (CL-17).
#[allow(clippy::too_many_arguments)]
pub fn recover(
    store: &Path,
    reference: &str,
    out: Option<&Path>,
    verify_only: bool,
    policy: &BudgetPolicy,
    allow_privileged_modes: bool,
) -> Result<Outcome, RecoverError> {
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

    // A lane entry without a string manifest_hash is a format violation the
    // JS meets as `undefined.slice` → uncaught TypeError (exit 1, no
    // receipt). The missing-key message is mirrored byte-exact; a non-string
    // hash gets a typed message (format-locked: minted lane entries always
    // carry the hash string).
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
    // CLASSIFICATION (contract-compatible correction): the script's
    // `JSON.parse(Buffer.toString("utf8"))` lossy-decodes invalid UTF-8 and
    // accepts floats/lone surrogates; the restricted-value-model parser
    // refuses those. No minted manifest contains them. Same exit path as the
    // JS SyntaxError for genuinely malformed bytes: exit 1, no receipt.
    let manifest =
        parse_json_bytes(&manifest_bytes).map_err(|err| RecoverError::new(err.to_string()))?;
    let payload = manifest
        .as_object()
        .and_then(|manifest| manifest.get("payload"))
        .and_then(JsonValue::as_object);
    let Some(payload) = payload else {
        // JS `manifest.payload.entries` with no usable payload: uncaught
        // TypeError. Mirrored byte-exact for the absent case.
        return Err(RecoverError::new(
            "Cannot read properties of undefined (reading 'entries')",
        ));
    };
    let entries = match payload.get("entries") {
        // JS `for (const entry of undefined)`: uncaught TypeError, mirrored.
        None => return Err(RecoverError::new("undefined is not iterable")),
        Some(JsonValue::Array(entries)) => entries,
        // Format-locked away (entries is always an array); typed, same exit path.
        Some(_) => {
            return Err(RecoverError::new(
                "recover/bad-manifest: payload.entries is not an array",
            ))
        }
    };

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

    // The output authority is acquired LAZILY on the first write attempt:
    // the script only ever creates `--out` through a per-entry `mkdir -p`,
    // so an empty manifest (or verify-only) must leave the path absent.
    let mut out_authority: Option<Rc<OutAuthority>> = None;
    let writing = out.is_some() && !verify_only;
    let mut deferred_links: Vec<(&str, Vec<String>, &checkpoint_format::JsonObject)> = Vec::new();

    for entry in entries {
        let Some(entry) = entry.as_object() else {
            // Format-locked away (entries are objects); the JS meets this as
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
            // CONTAINMENT CORRECTION (pre-classified contract-compatible
            // correction, C5): the JS `path.join(out, entry.path)` lets `..`
            // escape the output root; this port refuses the escaping path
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

        // File entry. A missing/non-string hash is a format violation the JS
        // meets as `undefined.slice` — uncaught. Same handling as the lane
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
        let content = match store_root.read_blob(policy, hash) {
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
        // A size mismatch is RECORDED but the file is still counted and
        // written (`recover.mjs:164`): the bytes are what the address says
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
                    // CL-17 (contract-compatible safety correction): setuid and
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
            // `durable_write` mirrors the engine's own restore content write
            // (atomic staging, `CONTENT_WRITE_FSYNC = false`) and creates the
            // parent chain like the script's `mkdir -p`. A mode-carrying
            // entry goes through `durable_write_with_mode` (sixth-audit
            // follow-up A-F1): the mode is fchmod'd onto the STAGING inode
            // BEFORE the publish rename, so the write→chmod window the JS
            // has — in which a hardlink swap onto the published name could
            // land the chmod on a store blob's inode — does not exist here;
            // the published bytes+mode are identical to the JS outcome.
            // A write failure propagates uncaught in the JS; same here
            // (exit 1, no receipt) — EXCEPT `fs/forbidden-identity`
            // (sixth-audit BLOCKER 1): an entry whose walk entered the
            // source store's INODE is a COUNTED per-entry failure (the
            // recovery law: one hostile entry must not cost the rest) — the
            // same counting discipline `recover/out-intersects-store` had,
            // with enforcement now in the effect's own traversal, immune to
            // mid-run renames.
            let published = match applied_mode {
                Some(mode) => authority.root.durable_write_with_mode(
                    entry_path,
                    &content,
                    mode,
                    PublishOptions::ATOMIC_ONLY,
                ),
                None => {
                    authority
                        .root
                        .durable_write(entry_path, &content, PublishOptions::ATOMIC_ONLY)
                }
            };
            if let Err(err) = published {
                // `fs/type-mismatch` is a manifest whose own paths collide
                // (a file where another entry needs a directory): the one
                // hostile entry is counted, the rest still comes back.
                if err.code == "fs/forbidden-identity" || err.code == "fs/type-mismatch" {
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

    let checkpoint = match record.get("short_serial") {
        Some(JsonValue::Str(serial)) => serial.clone(),
        // `short_serial ?? id.slice(0, 12)` — null falls through like absent.
        None | Some(JsonValue::Null) => slice12(&found.id).to_string(),
        // Format-locked away (serials are strings); rendered JS-style.
        Some(other) => js_display(Some(other)),
    };
    // Sixth-audit BLOCKER 2, receipt visibility: an ARMED operator override
    // for an operation-wide walk role is recorded on the receipt
    // (conditional member, the CL-17 pattern — absent on honest runs, so
    // the script-parity byte stream is untouched).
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
    Ok(Outcome {
        receipt,
        receipt_json,
        exit_code,
    })
}

/// `entry.path` when it must be usable — the script reads it only on the
/// write/error paths, so verify-only over a pathless entry still succeeds in
/// JS. A missing/non-string path on a USED path is a format violation the JS
/// meets as a path.join TypeError; typed here, same exit path (format-locked:
/// minted entries always carry a string path).
fn usable_path(entry_path: Option<&str>) -> Result<&str, RecoverError> {
    entry_path
        .ok_or_else(|| RecoverError::new("recover/bad-manifest: an entry path is not a string"))
}

/// The `--out` authority (CL-18, contract-compatible safety correction):
/// the rooted output handle, bound to the FINAL component of `out` by
/// no-follow open so the authority pins the witnessed inode — replacing the
/// out NAME after acquisition cannot redirect a single write, and a symlink
/// AT the final component fails typed instead of being followed (the
/// demanded behavior change over `create_dir_all` + a following open).
/// The source store's identity is registered FORBIDDEN on the handle
/// (CL-19, sixth-audit BLOCKER 1): every effect's own component walk
/// re-witnesses each opened directory and refuses the moment it ENTERS the
/// store's inode — by identity, not by any name-derived prefix, so a
/// mid-recovery rename of the store beneath `out` is caught wherever it
/// sits.
struct OutAuthority {
    root: PlatformRootedDir,
}

/// Lazily acquire the `--out` authority (see the lazy-acquire note at the
/// loop). This is the ONE acquisition helper — both the file arm and the
/// link arm go through it.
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

/// Acquire the output authority (the salvage `ReconstructAuthority::acquire`
/// pattern, minus the emptiness witness — recovery writes into existing
/// directories):
///
/// 1. Walk UP from `out`'s parent chain to the deepest existing ancestor;
///    that open is the one ambient acquisition (FS-THREAT-MODEL §4). The
///    probes on the way up are observations only.
/// 2. Descend component-by-component: each EXISTING component is bound by
///    `open_child_root` (no-follow, identity-witnessed); each MISSING one is
///    created handle-relative (`ensure_dir_all` — the script's `mkdir -p`
///    parity, intermediates included) and then bound. A symlink at ANY
///    component on the way down — the final one included — fails typed.
/// 3. The relationship to the source store is revalidated by HANDLE
///    IDENTITY (dev+inode), not path strings: binding the store's own inode
///    means `out` IS the store (final component) or is BENEATH it (more
///    components to go) — both are typed refusals raised BEFORE anything is
///    created or written (recover/out-is-store, recover/out-inside-store).
/// 4. The normal case — the store BENEATH `out` (recovering into the
///    project root above `.checkpoints`) — is NOT refused; instead the
///    store's identity is registered FORBIDDEN on the bound handle
///    (`RootedDir::forbid_identity`), so every later effect refuses the
///    moment its own walk enters the store's inode, under ANY name
///    (sixth-audit BLOCKER 1: no cached prefix to go stale).
fn acquire_out_authority(
    out: &Path,
    store_root: &PlatformRootedDir,
) -> Result<OutAuthority, RecoverError> {
    let display = out.display().to_string();
    let name = out
        .file_name()
        .ok_or_else(|| {
            RecoverError::new(format!(
                "recover/out-unnamed: output directory {display} has no final component"
            ))
        })?
        .to_string_lossy()
        .into_owned();
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // The parent's missing tail: walk up until a directory exists.
    let mut missing: Vec<String> = Vec::new();
    let mut anchor = parent.to_path_buf();
    while !anchor.is_dir() {
        let comp = anchor.file_name().and_then(|c| {
            anchor
                .parent()
                .map(|p| (c.to_string_lossy().into_owned(), p))
        });
        let Some((comp, next)) = comp else {
            return Err(RecoverError::new(format!(
                "recover/out-unreachable: no existing ancestor for output directory {display}"
            )));
        };
        missing.push(comp);
        anchor = next.to_path_buf();
    }
    missing.reverse();

    let store_id = store_root.identity();
    let mut cur =
        PlatformRootedDir::open(&anchor).map_err(|err| RecoverError::new(err.to_string()))?;
    let mut components = missing;
    components.push(name);
    let last_index = components.len() - 1;
    for (index, comp) in components.iter().enumerate() {
        if cur.identity() == store_id {
            // We are AT the store's inode with components still to descend
            // or create — refuse before touching anything beneath it.
            return Err(out_inside_store(&display));
        }
        match cur.open_child_root(comp) {
            Ok(child) => {
                if child.identity() == store_id {
                    return Err(if index == last_index {
                        out_is_store(&display)
                    } else {
                        out_inside_store(&display)
                    });
                }
                cur = child;
            }
            Err(err) if err.kind == ErrorKind::Io && err.code == "ENOENT" => {
                // Missing intermediate or final: create handle-relative
                // (mkdir -p parity), then bind by handle — a symlink
                // swapped in between fails no-follow, typed.
                cur.ensure_dir_all(comp)
                    .map_err(|err| RecoverError::new(err.to_string()))?;
                cur = cur
                    .open_child_root(comp)
                    .map_err(|err| RecoverError::new(err.to_string()))?;
            }
            // A symlink (or non-directory) at a component — the final one
            // included — is a typed refusal, never followed (CL-18).
            Err(err) => return Err(RecoverError::new(err.to_string())),
        }
    }
    // The bound handle must never act THROUGH the source store's inode,
    // wherever a rename may move it mid-recovery: register the identity as
    // forbidden. Enforcement now lives in every effect's own component walk
    // (checkpoint-fs, BLOCKER 1) — there is no name-derived prefix to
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
/// Parity note: the script's `symlink(2)` refuses with EEXIST when ANYTHING
/// already occupies the target path, while `RootedDir::create_symlink` has
/// the reconciler's unlink-for-replace discipline. Recovery is not
/// reconciliation — the script never replaces — so an existing entry is
/// detected by lstat first and reported as the EEXIST the script would
/// produce (this is the harness's obstruction scenario).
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
            // JS `symlink(undefined, …)` → TypeError, but the script's catch
            // counts ANY error from the try, so this too is a counted failure;
            // `Received undefined` is the Node message body.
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
        // Store-subtree protection (CL-19, BLOCKER 1) needs NO string check
        // here: the forbidden-identity enforcement lives in the walks these
        // very calls perform, and a typed refusal joins every other counted
        // failure below.
        let root = &authority.root;
        if components.len() > 1 {
            root.ensure_dir_all(&components[..components.len() - 1].join("/"))
                .map_err(|err| code_or_message(&err))?;
        }
        if root
            .metadata(&rel)
            .map_err(|err| code_or_message(&err))?
            .is_some()
        {
            // Anything occupying the path: the script's symlink() fails
            // EEXIST. Synthesized with the errno spelling, like Node.
            return Err("EEXIST".to_string());
        }
        root.create_symlink(&rel, target)
            .map_err(|err| code_or_message(&err))?;
        Ok(())
    })();
    counted.map_err(|code_or_msg| link_failure_message(&code_or_msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_failure_message_is_byte_exact() {
        assert_eq!(
            link_failure_message("EEXIST"),
            "could not create the symlink (EEXIST) — on Windows this needs Developer Mode or an elevated shell"
        );
    }
}
