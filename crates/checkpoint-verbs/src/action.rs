//! Selective reversal of a recorded action. The source and the expected
//! live image are immutable files lanes. Swapping them reverses an undo.
//! Only regular files participate. The restore executor still owns every
//! write, including removal of explicitly approved creations.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use checkpoint_capture::{is_ignored, IgnoreSet};
use checkpoint_cas::BlobReader;
use checkpoint_format::{
    error, hash_canonical, layout, CheckpointError, ContentHash, JsonObject, JsonValue, RecordId,
    StorePaths,
};
use checkpoint_history::lanes::{
    read_manifest, read_manifest_if_present, LaneRegistryReader, FILES_LANE, STATE_LANE,
};
use checkpoint_history::RecordStoreReader;
use checkpoint_reconcile::announce::{assess_delete_set, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_reconcile::execute::{
    confirm_plan_abort, execute_restore_with, ExecuteArgs, RestoreContext, RestorePlan,
};
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_reconcile::{LiveTreeAuthority, RestoreTarget, TreeManifest, VERB_RESTORE_FILES};

use crate::history_error::flatten;
use crate::payload::{ignore_set, IgnoreContext};
use crate::plan::{captured_store_paths, open_authority, plan_restore, RestoreSelection};
use crate::rescue_core::{RescueRef, RescueSink, StoreRescue};
use crate::restore_guard::RestoreGuard;
use crate::source_check::source_is_whole;

#[derive(Debug)]
pub struct Review {
    /// Binds direction, both immutable records, witnessed root, and rows.
    pub selection: String,
    pub rows: Vec<Row>,
    /// A measured, recoverable delete set requiring second confirmation.
    pub unusual: Option<String>,
    pub applied: bool,
}

#[derive(Debug)]
pub struct Row {
    pub path: String,
    /// What the action did, relative to the supplied before image.
    pub change: &'static str,
    /// `ready`, `already`, `conflict`, or `unsupported`.
    pub state: &'static str,
}

fn refuse(code: &'static str, message: impl Into<String>) -> CheckpointError {
    error::refusal(code, message, JsonObject::new())
}

fn changed() -> CheckpointError {
    refuse(
        "action/changed",
        "The selected files or approval changed. Review the exact paths again before applying.",
    )
}

struct Image {
    id: RecordId,
    payload: JsonValue,
    tree: TreeManifest,
}

impl Image {
    fn read(store: &StorePaths, blobs: &BlobReader, id: &str) -> Result<Self, CheckpointError> {
        let id = RecordId::new(id)?;
        let record = RecordStoreReader::new(&store.records_dir)
            .read(&id)
            .map_err(flatten)?;
        let lanes = LaneRegistryReader::engine_lanes();
        let payload = read_manifest(blobs, &lanes, &record, FILES_LANE).map_err(flatten)?;
        let tree = TreeManifest::from_payload(&payload)?;
        if read_manifest_if_present(blobs, &lanes, &record, STATE_LANE)
            .map_err(flatten)?
            .is_some()
        {
            return Err(refuse(
                "action/unsupported",
                "An action cannot restore state lanes.",
            ));
        }
        Ok(Self { id, payload, tree })
    }

    fn complete(&self, root_id: &str) -> bool {
        self.tree.root_id() == Some(root_id)
            && self.tree.scope().is_none()
            && self
                .payload
                .as_object()
                .and_then(|o| o.get("skipped"))
                .and_then(JsonValue::as_array)
                .is_some_and(<[_]>::is_empty)
    }
}

#[derive(Default)]
struct Pair<'a> {
    before: Option<&'a ManifestEntry>,
    after: Option<&'a ManifestEntry>,
}

impl Pair<'_> {
    fn change(&self) -> &'static str {
        if self.before.is_none() {
            "created"
        } else if self.after.is_none() {
            "deleted"
        } else {
            "modified"
        }
    }

    fn supported(&self) -> bool {
        self.before.into_iter().chain(self.after).all(|entry| {
            matches!(entry, ManifestEntry::File { hash: Some(_), size: Some(_), mode: Some(mode), .. }
                if mode & !0o777 == 0)
        })
    }

    fn state(&self, authority: &LiveTreeAuthority, path: &str) -> &'static str {
        match live(authority, path) {
            Ok(entry) if entry.as_ref() == self.before => "already",
            Ok(entry) if entry.as_ref() == self.after => "ready",
            Ok(_) => "conflict",
            Err(_) => "unsupported",
        }
    }
}

/// An absent file is evidence only when the path could actually be
/// inspected. A directory or link there must never mean "absent".
fn live(
    authority: &LiveTreeAuthority,
    path: &str,
) -> Result<Option<ManifestEntry>, CheckpointError> {
    if authority.folds_under(path) {
        return Err(changed());
    }
    let Some(meta) = authority.action_file_metadata(path)? else {
        return Ok(None);
    };
    let hash = authority.hash_file_observed(path)?.ok_or_else(changed)?;
    if authority.action_file_metadata(path)? != Some(meta) {
        return Err(changed());
    }
    Ok(Some(ManifestEntry::File {
        path: path.to_string(),
        hash: Some(hash),
        size: Some(meta.len),
        mode: meta.mode,
    }))
}

type Pairs<'a> = BTreeMap<&'a str, Pair<'a>>;

fn compare(
    authority: &LiveTreeAuthority,
    before: &Image,
    after: &Image,
    pairs: &Pairs<'_>,
    requested: &BTreeSet<&str>,
    ignore: &IgnoreSet,
    current: &[String],
) -> Result<Review, CheckpointError> {
    let mut rows = Vec::new();
    for (&path, pair) in pairs {
        if pair.before == pair.after || (!requested.is_empty() && !requested.contains(path)) {
            continue;
        }
        // A file/directory exchange would give a file selector subtree
        // meaning on one side. Never plan either side as a file action.
        let prefix = format!("{path}/");
        let unsupported = !pair.supported()
            || path.trim() != path
            || path.contains('\\')
            || is_ignored(path, ignore)
            || path
                .split('/')
                .any(|name| matches!(name, ".git" | ".checkpoints"))
            || path
                .match_indices('/')
                .any(|(i, _)| pairs.contains_key(&path[..i]))
            || pairs
                .range(prefix.as_str()..)
                .next()
                .is_some_and(|(p, _)| p.starts_with(&prefix));
        let state = if unsupported {
            "unsupported"
        } else {
            pair.state(authority, path)
        };
        rows.push(Row {
            path: path.to_string(),
            change: pair.change(),
            state,
        });
    }
    if !requested.is_empty() && rows.len() != requested.len() {
        return Err(refuse(
            "action/paths",
            "Every path must name one changed file in this action.",
        ));
    }
    authority.revalidate_binding()?;
    let selection = hash_canonical(&JsonValue::Array(vec![
        JsonValue::from("action/reverse/v1"),
        JsonValue::from(before.id.as_str()),
        JsonValue::from(after.id.as_str()),
        JsonValue::from(authority.identity_summary()),
        JsonValue::Array(
            current
                .iter()
                .map(|p| JsonValue::from(p.as_str()))
                .collect(),
        ),
        JsonValue::Array(
            rows.iter()
                .map(|row| {
                    JsonValue::Array(vec![
                        JsonValue::from(row.path.as_str()),
                        JsonValue::from(row.change),
                        JsonValue::from(row.state),
                    ])
                })
                .collect(),
        ),
    ]))?;
    Ok(Review {
        selection,
        rows,
        unusual: None,
        applied: false,
    })
}

fn verified_files<'a>(
    blobs: &BlobReader,
    requested: &BTreeSet<&'a str>,
    pairs: &Pairs<'a>,
) -> Result<BTreeMap<&'a str, &'a ManifestEntry>, CheckpointError> {
    // The executor verifies new bytes while writing. Verify both images
    // up front as well, so a missing/corrupt redo blob stops even a delete.
    let mut expected = BTreeMap::new();
    for &path in requested {
        let pair = &pairs[path];
        for entry in pair.before.into_iter().chain(pair.after) {
            if let ManifestEntry::File {
                hash: Some(hash),
                size: Some(size),
                ..
            } = entry
            {
                let content = blobs.read_bytes_bounded(&ContentHash::new(hash.clone())?, *size)?;
                if content.len() as u64 != *size {
                    return Err(refuse(
                        "action/incomplete",
                        "The saved file size does not match its contents.",
                    ));
                }
            }
        }
        if let Some(entry) = pair.after {
            expected.insert(path, entry);
        }
    }
    Ok(expected)
}

/// Preview the action's changes (all when `paths` is empty). To apply,
/// supply exact paths and the matching preview's selection. A mixed
/// selection refuses as a unit. The caller verifies that both captures
/// used the same action exclusion policy and that it remains in force.
pub fn reverse(
    store: &Path,
    root: &Path,
    before: &str,
    after: &str,
    paths: &[&str],
    approval: Option<&str>,
) -> Result<Review, CheckpointError> {
    reverse_with(
        store,
        root,
        before,
        after,
        paths,
        approval.map(|selection| Approval {
            selection,
            confirm_unusual: false,
        }),
        || Ok(()),
    )
}

pub struct Approval<'a> {
    pub selection: &'a str,
    pub confirm_unusual: bool,
}

/// As in [`reverse`], with an explicit second confirmation for unusually
/// large removals and a receipt to persist after review, before execution.
pub fn reverse_with(
    store: &Path,
    root: &Path,
    before: &str,
    after: &str,
    paths: &[&str],
    approval: Option<Approval<'_>>,
    record: impl FnOnce() -> Result<(), CheckpointError>,
) -> Result<Review, CheckpointError> {
    let requested: BTreeSet<_> = paths.iter().copied().collect();
    if requested.len() != paths.len() || (approval.is_some() && paths.is_empty()) {
        return Err(refuse(
            "action/paths",
            "Supply the exact file paths to reverse, each once.",
        ));
    }
    let guard = if approval.is_some() {
        Some(RestoreGuard::acquire(store)?)
    } else {
        RestoreGuard::probe(store)?;
        None
    };
    let store = layout(store);
    let blobs = BlobReader::new(&store);
    let before = Image::read(&store, &blobs, before)?;
    let after = Image::read(&store, &blobs, after)?;
    let authority = open_authority(root)?;
    let root_id = checkpoint_capture::payload::root_identity(root);
    if !before.complete(&root_id)
        || !after.complete(&root_id)
        || before.tree.ignore_patterns() != after.tree.ignore_patterns()
    {
        return Err(refuse(
            "action/incomplete",
            "Both captures must cover this root with the same exclusions.",
        ));
    }
    let current = authority.current_ignore()?;
    let ignore = ignore_set(&before.payload, IgnoreContext::Take)?.with_patterns(&current);

    let mut pairs = Pairs::new();
    for entry in before.tree.entries() {
        pairs.entry(entry.path()).or_default().before = Some(entry);
    }
    for entry in after.tree.entries() {
        pairs.entry(entry.path()).or_default().after = Some(entry);
    }
    let mut review = compare(
        &authority, &before, &after, &pairs, &requested, &ignore, &current,
    )?;
    if requested.is_empty() || review.rows.iter().any(|row| row.state != "ready") {
        return if approval.is_none() {
            Ok(review)
        } else {
            Err(changed())
        };
    }

    let selectors: Vec<_> = review.rows.iter().map(|r| r.path.clone()).collect();
    let created: Vec<_> = review
        .rows
        .iter()
        .filter(|r| r.change == "created")
        .map(|r| r.path.clone())
        .collect();
    let planned = plan_restore(
        &before.payload,
        root,
        &authority,
        Some(&store.root),
        Vec::new(),
        RestoreSelection::Action {
            selectors: selectors.clone(),
            created: &created,
        },
        false,
    )?;
    let plan = &planned.plan;
    if plan.current_ignore.patterns != current
        || !plan.skipped_writes().is_empty()
        || !planned.left_alone.is_empty()
        || plan.entries.len() + plan.delete_paths.len() != selectors.len()
        || plan
            .entries
            .iter()
            .any(|e| !requested.contains(e.path()) || pairs[e.path()].before.is_none())
        || plan.delete_paths.iter().collect::<BTreeSet<_>>() != created.iter().collect()
    {
        return Err(changed());
    }
    let ctx = RestoreContext {
        target: Some(RestoreTarget {
            verb: VERB_RESTORE_FILES.to_string(),
            target_id: before.id.as_str().to_string(),
            target_head: None,
            target_ref: before.id.as_str().to_string(),
            scope: Some(selectors.clone()),
            resolved_scope: None,
        }),
        supersede: None,
    };
    let captured = (!created.is_empty())
        .then(|| captured_store_paths(&store))
        .transpose()?;
    let mut rehearsal = ExecuteArgs {
        control_dir: store.root.join("restore"),
        control: None,
        dry_run: true,
    };
    if let Some(guard) = &guard {
        rehearsal = ExecuteArgs::held(rehearsal.control_dir, guard.control());
        rehearsal.dry_run = true;
    }
    let measured = execute_restore_with::<StoreRescue>(
        &authority,
        plan,
        &rehearsal,
        None,
        None,
        None,
        captured.as_ref(),
        DEFAULT_DELETE_THRESHOLDS,
        &ctx,
    )?
    .announcement;
    let risk = assess_delete_set(&measured, captured.as_ref(), DEFAULT_DELETE_THRESHOLDS);
    // Only size, count and share are overridable. Unknown coverage,
    // exclusions and new assessment reasons must never be waved through.
    if risk.cannot_tell
        || !risk.never_captured.is_empty()
        || risk.reasons.iter().any(|(code, _)| {
            !matches!(
                code.as_str(),
                "count-over-threshold" | "bytes-over-threshold" | "share-over-threshold"
            )
        })
    {
        return Err(refuse(
            "action/unsafe",
            "Cannot verify the selected removals against the saves and exclusions. Use action recover for a separate copy.",
        ));
    }
    review.unusual = risk.unusual.then(|| risk.details());
    let digest = RestorePlan::consequence_digest(&measured, &risk)?;
    review.selection = hash_canonical(&JsonValue::Array(vec![
        review.selection.into(),
        digest.as_str().into(),
    ]))?;
    let (Some(guard), Some(approval)) = (guard, approval) else {
        return Ok(review);
    };
    if approval.selection != review.selection {
        return Err(changed());
    }
    if risk.unusual && !approval.confirm_unusual {
        return Err(refuse(
            "action/unusual-delete-set",
            format!(
                "{}. Review the selected removals and add --confirm-unusual beside --yes.",
                risk.details()
            ),
        ));
    }
    let expected = verified_files(&blobs, &requested, &pairs)?;
    source_is_whole(&store, &before.id, &blobs, &planned)?;
    // The context-aware confirmation measures scoped deletes without
    // pruning directories. No superseded intent means no abort privileges.
    let token = confirm_plan_abort(
        &authority,
        plan,
        captured.as_ref(),
        DEFAULT_DELETE_THRESHOLDS,
        risk.unusual && approval.confirm_unusual,
        &ctx,
    )?;
    if !token.matches_consequence(&digest) {
        return Err(changed());
    }
    let rescue = CheckedRescue {
        selectors,
        current,
        expected,
        inner: StoreRescue {
            store_root: store.root.clone(),
            basis: "action".to_string(),
            floor_paths: plan.floor_paths.clone(),
            ignore: Some(ignore),
        },
    };
    record()?;
    execute_restore_with(
        &authority,
        plan,
        &ExecuteArgs::held(store.root.join("restore"), guard.control()),
        Some(&token),
        Some(&rescue),
        Some(&blobs),
        captured.as_ref(),
        DEFAULT_DELETE_THRESHOLDS,
        &ctx,
    )?;
    for &path in &requested {
        if !matches!(live(&authority, path), Ok(entry) if entry.as_ref() == pairs[path].before) {
            return Err(refuse(
                "action/verification",
                "Cannot verify all files after reversal. Check the selected paths and the rescue before retrying.",
            ));
        }
    }
    Ok(Review {
        applied: true,
        ..review
    })
}

/// Ordinary restores rescue whatever is present. Here even a newly rescued
/// edit is a conflict: it was absent from the action's approved after-image.
/// The executor then compares those digests again at replacement or unlink.
struct CheckedRescue<'a> {
    selectors: Vec<String>,
    current: Vec<String>,
    expected: BTreeMap<&'a str, &'a ManifestEntry>,
    inner: StoreRescue,
}

impl RescueSink for CheckedRescue<'_> {
    fn capture(&self, _root: &Path) -> Result<RescueRef, CheckpointError> {
        Err(changed())
    }

    fn capture_from_authority(
        &self,
        authority: &LiveTreeAuthority,
        _required: &[&str],
    ) -> Result<RescueRef, CheckpointError> {
        // Do not publish any bytes from the live tree. Only after the
        // entire scoped capture matches the already verified objects can
        // the rescue head be made. Required paths never override exclusions.
        let selectors = Some(self.selectors.as_slice());
        let request = self.inner.capture_request(selectors);
        let outcome = authority.capture_rescue_files(request, &[], &mut HashOnly)?;
        let actual = TreeManifest::from_payload(&outcome.payload)?;
        if authority.current_ignore()? != self.current
            || !outcome.notices.is_empty()
            || actual.scope() != selectors
            || actual.resolved_selectors().is_some()
            || actual.entries().len() != self.expected.len()
            || actual
                .entries()
                .iter()
                .any(|e| self.expected.get(e.path()) != Some(&e))
        {
            return Err(changed());
        }
        // A capture cannot distinguish a missing leaf from an empty
        // directory or a file from a hard link. Recheck those facts too.
        for path in &self.selectors {
            let meta = authority.action_file_metadata(path)?;
            if meta.is_some() != self.expected.contains_key(path.as_str()) {
                return Err(changed());
            }
        }
        let publisher = checkpoint_store::Publisher::open(&self.inner.store_root)?;
        Ok(self
            .inner
            .publish_rescue(publisher, authority, selectors, outcome)?
            .0)
    }
}

struct HashOnly;

impl checkpoint_capture::CaptureSink for HashOnly {
    fn blob(&mut self, bytes: &[u8]) -> Result<String, CheckpointError> {
        Ok(checkpoint_format::sha256_hex(bytes))
    }

    fn blob_prehashed(&mut self, _bytes: &[u8], hash: &str) -> Result<String, CheckpointError> {
        Ok(hash.to_string())
    }
}

#[cfg(test)]
mod tests;
