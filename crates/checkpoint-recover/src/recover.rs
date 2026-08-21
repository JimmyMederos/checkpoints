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
use checkpoint_fs::{validate_rel_path, PublishOptions, StdRootedDir};

use crate::receipt::{render_receipt, BadEntry, Receipt};
use crate::store::{find_record, js_display, node_fs_error, StoreRoot};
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
/// `store.rs`); the `--out` side was always contained (C5).
pub fn recover(
    store: &Path,
    reference: &str,
    out: Option<&Path>,
    verify_only: bool,
    policy: &BudgetPolicy,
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
                "Cannot read properties of undefined (reading 'slice')",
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

    // The output root is opened LAZILY on the first write attempt: the
    // script only ever creates `--out` through a per-entry `mkdir -p`, so an
    // empty manifest (or verify-only) must leave the path absent.
    let mut out_root: Option<Rc<StdRootedDir>> = None;
    let writing = out.is_some() && !verify_only;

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
            let link_result = place_link(
                out.expect("writing implies out"),
                &mut out_root,
                &components,
                entry,
            );
            if let Err(message) = link_result {
                bad.push(BadEntry {
                    path: entry_path.to_string(),
                    error: message,
                });
            }
            continue;
        }

        // File entry. A missing/non-string hash is a format violation the JS
        // meets as `undefined.slice` — uncaught. Same handling as the lane
        // entry's manifest_hash above.
        let hash = match entry.get("hash") {
            None => {
                return Err(RecoverError::new(
                    "Cannot read properties of undefined (reading 'slice')",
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
            if let Err(err) = validate_rel_path(entry_path) {
                bad.push(BadEntry {
                    path: entry_path.to_string(),
                    error: err.to_string(),
                });
                continue;
            }
            let out = out.expect("writing implies out");
            let root = ensure_out_root(out, &mut out_root)?;
            // `durable_write` mirrors the engine's own restore content write
            // (atomic staging, `CONTENT_WRITE_FSYNC = false`) and creates the
            // parent chain like the script's `mkdir -p`. A write failure
            // propagates uncaught in the JS; same here (exit 1, no receipt).
            root.durable_write(entry_path, &content, PublishOptions::ATOMIC_ONLY)
                .map_err(|err| RecoverError::new(err.to_string()))?;
            // `entry.mode !== undefined && process.platform !== "win32"`.
            // MODE_MASK (0o7777) is applied inside checkpoint-fs — a
            // contract-compatible hardening for hand-crafted manifests; minted
            // modes never carry bits outside the mask.
            #[cfg(not(windows))]
            if let Some(mode_value) = entry.get("mode") {
                let mode = mode_value
                    .as_int()
                    .and_then(|mode| u32::try_from(mode).ok())
                    .ok_or_else(|| {
                        RecoverError::new(
                            "recover/bad-manifest: an entry mode is not a non-negative integer",
                        )
                    })?;
                // A chmod failure propagates uncaught in the JS (the
                // mutation battery's M1 kill path is exactly ENOENT chmod).
                root.chmod(entry_path, mode)
                    .map_err(|err| RecoverError::new(err.to_string()))?;
            }
        }
    }

    let checkpoint = match record.get("short_serial") {
        Some(JsonValue::Str(serial)) => serial.clone(),
        // `short_serial ?? id.slice(0, 12)` — null falls through like absent.
        None | Some(JsonValue::Null) => slice12(&found.id).to_string(),
        // Format-locked away (serials are strings); rendered JS-style.
        Some(other) => js_display(Some(other)),
    };
    let receipt = Receipt {
        checkpoint,
        id: found.id.clone(),
        captured_at: payload.get("captured_at").cloned(),
        entries: entries.len(),
        files,
        links,
        bytes,
        bad,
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

/// Lazily create and open the `--out` root (see the lazy-open note at the
/// loop). `create_dir_all` mirrors the script's `mkdir(dirname, recursive)`;
/// its failure carries the Node fs message spelling.
fn ensure_out_root<'a>(
    out: &Path,
    slot: &'a mut Option<Rc<StdRootedDir>>,
) -> Result<&'a StdRootedDir, RecoverError> {
    if slot.is_none() {
        std::fs::create_dir_all(out).map_err(|err| node_fs_error("mkdir", &err, out))?;
        let root = StdRootedDir::open(out).map_err(|err| RecoverError::new(err.to_string()))?;
        *slot = Some(Rc::new(root));
    }
    Ok(slot.as_ref().expect("just opened").as_ref())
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
    out_root: &mut Option<Rc<StdRootedDir>>,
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
        if out_root.is_none() {
            std::fs::create_dir_all(out).map_err(|err| checkpoint_format::os_code(&err))?;
            let root = StdRootedDir::open(out).map_err(|err| code_or_message(&err))?;
            *out_root = Some(Rc::new(root));
        }
        let root = out_root.as_ref().expect("just opened").as_ref();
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
