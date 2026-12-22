//! Saving a workspace's project data into the registry's store, and proving
//! the save before anything is deleted.
//!
//! [`save_workspace`] is `ckpt ws save`: the tree is captured under its
//! effective `.ckptignore` (its own, else the project's: see
//! [`crate::policy`]) by the same machinery `ckpt save` uses and committed with
//! `checkpoint_if_changed` semantics onto the workspace's own head, named by
//! the workspace id. An unchanged tree writes nothing. Saving into the
//! project's store means the workspace's content dedups against the
//! project's own.
//!
//! The same save is the rescue of a reclaim, followed by two checks that a
//! reclaim will not skip:
//!
//! - [`verify_objects`]: every object the checkpoint's files manifest names
//!   is read back from the store and re-hashed (`BlobReader::read_bytes`
//!   never serves bytes that fail their address), and its length matches the
//!   manifest's claim;
//! - [`check_tree`]: the tree is walked again under the same policy and
//!   compared with the head's manifest, so every non-ignored file the
//!   classification sees is in the checkpoint with the same content, and the
//!   checkpoint holds nothing the tree lost.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_capture::stat::default_threads;
use checkpoint_capture::Boundary;
use checkpoint_cas::BlobReader;
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, ContentHash, JsonObject, JsonValue, StorePaths};
use checkpoint_fs::{lexical_resolve, PlatformRootedDir};
use checkpoint_history::heads::CurrentHead;
use checkpoint_history::StoreReader;
use checkpoint_reconcile::manifest::{ManifestEntry, TreeManifest};
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint_if_changed,
    checkpoint_if_changed_and_tag_workspace, CheckpointArgs, WorkspaceSave,
};
use checkpoint_store::seam::crash_point;
use checkpoint_store::{HeadStore, Publisher};

use crate::classify::Policy;
use crate::observe::{observe_files, Walked};
use crate::policy::{self, ResolvedPolicy};
use crate::registry::{
    liveness, now_iso, read_marker_at, MarkerState, PathState, Record, Registry, STATE_READY,
};
use crate::saved::{self, Saved};

/// The store identity a save is stamped with (from the store's config).
#[derive(Debug, Clone)]
pub struct StoreIdentity {
    pub project_id: String,
    pub root_id: String,
}

/// The head that holds a workspace's saves: the workspace id itself
/// (`ws-<16 hex>`, which is a valid head name).
pub fn head_name(workspace_id: &str) -> &str {
    workspace_id
}

/// Who asks for a save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedBy {
    /// A person, or a command for one: `undo` can take it back.
    Hand,
    /// A run of `ckpt protect`: no row of the journal has it, so `undo` does not.
    Run,
}

/// The checkpoint that `head` is at.
fn tip_of(store: &Path, head: &str) -> Result<Option<String>, CheckpointError> {
    let heads = StoreReader::new(store).heads;
    let unread = |err: checkpoint_history::Error| err.into_checkpoint("read the workspace head");
    if !heads.exists(head).map_err(unread)? {
        return Ok(None);
    }
    let at = heads.read(head).map_err(unread)?;
    let id = at.as_object().and_then(|at| at.get("checkpoint_id"));
    Ok(id.and_then(JsonValue::as_str).map(str::to_owned))
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// A capture notice (something the capture skipped or flagged).
#[derive(Debug, Clone)]
pub struct SaveNotice {
    pub code: String,
    pub level: String,
    pub total_skipped: usize,
    pub rows: Vec<(String, String)>,
}

/// One save of a tree onto a workspace head.
#[derive(Debug, Clone)]
pub struct SaveReceipt {
    pub head: String,
    pub checkpoint_id: String,
    pub serial: String,
    /// The tree matched the head's tip, so nothing was written.
    pub unchanged: bool,
    pub notices: Vec<SaveNotice>,
    /// What the store said while it saved, such as `journal/damaged-line`:
    /// rows of `level`, `code` and `message`.
    pub store_notices: Vec<JsonObject>,
}

/// `ws save` and the rescue of a reclaim need a project head: saving a
/// workspace head into a store that has no current head would make the
/// workspace's line the store's current one (`checkpoint` sets `current`
/// when none is set), and the project's next plain `ckpt save` would then
/// land on it.
pub fn require_project_head(store: &Path) -> Result<(), CheckpointError> {
    let reader = StoreReader::new(store);
    let named = match reader.heads.current() {
        Ok(CurrentHead::Name(value)) => value.as_str().is_some(),
        Ok(_) => false,
        Err(err) => return Err(err.into_checkpoint("read the current head")),
    };
    if named {
        Ok(())
    } else {
        Err(refusal(
            "ws/no-project-head",
            format!(
                "this store has no current head yet; save the project first ({}) so a \
                 workspace's save line never becomes the project's",
                super::advice::first_project_save(store)
            ),
            JsonObject::from([("store", JsonValue::from(store.display().to_string()))]),
        ))
    }
}

/// Capture `tree` onto `head` and make sure the head names the workspace.
pub(crate) fn save_and_tag(
    registry: &Registry,
    ident: &StoreIdentity,
    workspace_id: &str,
    tree: &Path,
    policy: &ResolvedPolicy,
) -> Result<SaveReceipt, CheckpointError> {
    save_and_tag_with_transaction(
        registry,
        ident,
        workspace_id,
        tree,
        policy,
        TagTransaction::Separate,
    )
}

/// [`save_and_tag`], with the checkpoint and its head's tag published under
/// one store lock (as `ws save` does), not one lock each: a recycle's rescue,
/// one lock round fewer. A crash between the two (`ws-save:saved-head-untagged`)
/// leaves what it left before: the checkpoint published, its head not tagged.
pub(crate) fn save_and_tag_once(
    registry: &Registry,
    ident: &StoreIdentity,
    workspace_id: &str,
    tree: &Path,
    policy: &ResolvedPolicy,
) -> Result<SaveReceipt, CheckpointError> {
    save_and_tag_with_transaction(
        registry,
        ident,
        workspace_id,
        tree,
        policy,
        TagTransaction::Combined(SavedBy::Hand),
    )
}

#[derive(Clone, Copy)]
enum TagTransaction {
    Separate,
    Combined(SavedBy),
}

/// Where another save came between reading the files and storing them, this one
/// can have the older files: they are read again, once.
fn save_and_tag_with_transaction(
    registry: &Registry,
    ident: &StoreIdentity,
    workspace_id: &str,
    tree: &Path,
    policy: &ResolvedPolicy,
    transaction: TagTransaction,
) -> Result<SaveReceipt, CheckpointError> {
    let save = || save_and_tag_now(registry, ident, workspace_id, tree, policy, transaction);
    save().or_else(|err| {
        if err.code == "head/moved" {
            save()
        } else {
            Err(err)
        }
    })
}

fn save_and_tag_now(
    registry: &Registry,
    ident: &StoreIdentity,
    workspace_id: &str,
    tree: &Path,
    policy: &ResolvedPolicy,
    transaction: TagTransaction,
) -> Result<SaveReceipt, CheckpointError> {
    let store = registry.store();
    let head = head_name(workspace_id);
    require_project_head(store)?;
    let publisher = Publisher::open(store)?;
    // The capture applies the policy the caller resolved (the tree's own
    // file or the inherited one), not whatever it would read from the tree.
    let request = CaptureRequest {
        store_root: Some(store.to_path_buf()),
        ignore: Some(policy.ignore.clone()),
        ..CaptureRequest::default()
    };
    let from = tip_of(store, head)?;
    let captured = lexical_resolve(tree);
    let (payload, notices) = captured_files_lane_with_notices(&publisher, &captured, &request)?;
    let ts = now_iso();
    let args = CheckpointArgs {
        lanes: vec![("files".to_string(), payload)],
        producer_app: "ckpt",
        producer_version: env!("CARGO_PKG_VERSION"),
        ts: &ts,
        parent: None,
        head: Some(head),
        promote: false,
        source_tree: Some(&captured),
        message: None,
    };
    let receipt = match transaction {
        TagTransaction::Combined(by) => checkpoint_if_changed_and_tag_workspace(
            &publisher,
            &ident.project_id,
            &ident.root_id,
            now_epoch_ms,
            &args,
            &WorkspaceSave {
                workspace_id,
                automatic: by == SavedBy::Run,
                from: from.as_deref(),
            },
        )?,
        TagTransaction::Separate => {
            let receipt = checkpoint_if_changed(
                &publisher,
                &ident.project_id,
                &ident.root_id,
                now_epoch_ms,
                &args,
            )?;
            crash_point("ws-save:saved-head-untagged");
            registry.locked("ws-save", || {
                let publisher = Publisher::open(store)?;
                HeadStore::new(&publisher).set_workspace(head, workspace_id)?;
                Ok(())
            })?;
            receipt
        }
    };
    Ok(SaveReceipt {
        head: head.to_string(),
        checkpoint_id: receipt.record.id().as_str().to_string(),
        serial: receipt
            .record
            .short_serial()
            .unwrap_or_default()
            .to_string(),
        unchanged: receipt.unchanged,
        notices: notices
            .into_iter()
            .map(|n| SaveNotice {
                code: n.code,
                level: n.level,
                total_skipped: n.total_skipped,
                rows: n.rows,
            })
            .collect(),
        store_notices: receipt.notices,
    })
}

/// Why a record cannot be acted on at its registered path. A tree that is to be
/// deleted or used again needs its marker, whatever Git says of it.
pub(crate) fn require_live(store: &Path, record: &Record) -> Result<(), CheckpointError> {
    let live = liveness(record);
    let details = |extra: &[(&'static str, JsonValue)]| {
        let mut o = JsonObject::from([
            (
                "workspace_id",
                JsonValue::from(record.workspace_id.as_str()),
            ),
            ("path", JsonValue::from(record.path.as_str())),
        ]);
        for (k, v) in extra {
            o.set(*k, v.clone());
        }
        o
    };
    match (&live.path, &live.marker) {
        (PathState::Missing, _) => Err(refusal(
            "ws/tree-missing",
            format!(
                "{} is not at its registered path {}; {}",
                record.name,
                record.path,
                super::advice::tree_moved(&record.path)
            ),
            details(&[]),
        )),
        (PathState::NotDirectory, _) => Err(refusal(
            "ws/not-a-directory",
            format!("{} is not a directory", record.path),
            details(&[]),
        )),
        (PathState::Unreadable(why), _) => Err(refusal(
            "ws/path-unreadable",
            format!("cannot inspect {}: {why}", record.path),
            details(&[]),
        )),
        (PathState::Ok, MarkerState::Ok) => Ok(()),
        (PathState::Ok, MarkerState::Missing | MarkerState::ById) => Err(refusal(
            "ws/marker-missing",
            format!(
                "{} has no {} marker, so it cannot be shown to be the workspace the registry \
                 means; {}",
                record.path,
                crate::registry::MARKER_FILE,
                super::advice::marker_missing(store, &record.path)
            ),
            details(&[]),
        )),
        (PathState::Ok, MarkerState::Mismatch) => Err(refusal(
            "ws/marker-mismatch",
            format!(
                "the {} marker in {} names another workspace than {}",
                crate::registry::MARKER_FILE,
                record.path,
                record.workspace_id
            ),
            details(&[]),
        )),
        (PathState::Ok, MarkerState::Unreadable(why)) => Err(refusal(
            "ws/marker-unreadable",
            format!("cannot read the marker in {}: {why}", record.path),
            details(&[]),
        )),
        (PathState::Ok, MarkerState::NotChecked) => Err(refusal(
            "ws/path-unreadable",
            format!("cannot inspect {}", record.path),
            details(&[]),
        )),
    }
}

/// The outcome of `ws save`.
#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub record: Record,
    pub receipt: SaveReceipt,
    /// Files and bytes the save covers (everything not ignored).
    pub files: u64,
    pub bytes: u64,
    /// The `.ckptignore` the save was made under, and where it came from.
    pub policy: ResolvedPolicy,
}

/// `ckpt ws save`: capture the workspace's tree onto its head and record it.
///
/// Refuses unless the record is `ready` and the marker, the registry and the
/// directory agree. Updates `last_seen_at`, `rescue_head` (the workspace's
/// head), `policy_hash`, and, the first time, `base` (the checkpoint and
/// the git revision the workspace's saved line starts from).
pub fn save_workspace(
    registry: &Registry,
    ident: &StoreIdentity,
    record: &Record,
    by: SavedBy,
) -> Result<SaveOutcome, CheckpointError> {
    if record.state != STATE_READY {
        return Err(refusal(
            "ws/not-ready",
            format!(
                "{} is {}, not ready; it cannot be saved{}",
                record.name,
                record.state,
                super::advice::and_if_removed(registry.store(), record)
            ),
            JsonObject::from([("state", JsonValue::from(record.state.as_str()))]),
        ));
    }
    if !liveness(record).is_ok() {
        require_live(registry.store(), record)?;
    }
    registry.refuse_anothers(record)?;
    let tree = Path::new(&record.path);
    let policy = policy::resolve(tree, registry.store())?;
    let receipt = save_and_tag_with_transaction(
        registry,
        ident,
        &record.workspace_id,
        tree,
        &policy,
        TagTransaction::Combined(by),
    )?;
    crash_point("ws-save:tagged-record-unwritten");
    let policy_hash = policy.hash.clone();
    let vcs_rev = git_head(tree);
    let checkpoint = receipt.checkpoint_id.clone();
    let head = receipt.head.clone();
    let (updated, ()) = registry.update("ws-save", &record.workspace_id, |r| {
        if r.state != STATE_READY {
            return Err(refusal(
                "ws/not-ready",
                format!("{} became {} while it was being saved", r.name, r.state),
                JsonObject::new(),
            ));
        }
        r.last_seen_at = now_iso();
        r.rescue_head = Some(head.clone());
        r.policy_hash = policy_hash.clone();
        if r.base_checkpoint.is_none() {
            r.base_checkpoint = Some(checkpoint.clone());
            r.base_vcs_rev = vcs_rev.clone();
        }
        Ok(())
    })?;
    let (files, bytes) = covered(registry.store(), tree, &receipt.head)?;
    Ok(SaveOutcome {
        record: updated,
        receipt,
        files,
        bytes,
        policy,
    })
}

/// What the head's manifest covers, from the head itself (so the numbers are
/// what was saved, not what a fresh walk says).
fn covered(store: &Path, _tree: &Path, head: &str) -> Result<(u64, u64), CheckpointError> {
    let reader = StoreReader::new(store);
    let resolved = reader
        .resolve(Some(head))
        .map_err(|e| e.into_checkpoint("resolve the workspace head"))?;
    let manifest = saved::load_manifest(&reader, &resolved.id).map_err(|why| {
        refusal(
            "ws/rescue-unverified",
            format!("the saved manifest could not be read: {why}"),
            JsonObject::new(),
        )
    })?;
    let mut files = 0;
    let mut bytes = 0;
    for entry in manifest.entries() {
        files += 1;
        if let ManifestEntry::File { size, .. } = entry {
            bytes += size.unwrap_or(0);
        }
    }
    Ok((files, bytes))
}

/// The tree's git HEAD, best effort (a tree without git has none).
fn git_head(tree: &Path) -> Option<String> {
    crate::git_metadata::head(tree)
}

/// The result of looking at a tree against a workspace head.
pub(crate) struct TreeCheck {
    pub saved: Saved,
    pub walked: Walked,
    /// The head's checkpoint and the manifest the tree was compared with,
    /// for a caller that asked to keep it ([`check_tree_keeping`]).
    pub held: Option<(String, TreeManifest)>,
}

/// Walk `root` under `policy` (the one the save used) and say whether the project data
/// is exactly what `head` holds. The walk is the one `save` uses, so "what is
/// project data" cannot drift from "what a save captures".
pub(crate) fn check_tree(
    store: &Path,
    root: &Path,
    head: &str,
    expect: Option<checkpoint_fs::HandleIdentity>,
    policy: &ResolvedPolicy,
) -> Result<TreeCheck, CheckpointError> {
    check_tree_inner(store, root, head, expect, policy, false)
}

/// [`check_tree`], keeping the head's manifest it read (`held`), so the
/// caller need not read it from the store again.
pub(crate) fn check_tree_keeping(
    store: &Path,
    root: &Path,
    head: &str,
    policy: &ResolvedPolicy,
) -> Result<TreeCheck, CheckpointError> {
    check_tree_inner(store, root, head, None, policy, true)
}

fn check_tree_inner(
    store: &Path,
    root: &Path,
    head: &str,
    expect: Option<checkpoint_fs::HandleIdentity>,
    policy: &ResolvedPolicy,
    keep: bool,
) -> Result<TreeCheck, CheckpointError> {
    let root = lexical_resolve(root);
    let store_root = lexical_resolve(store);
    let rooted = PlatformRootedDir::open(&root)?;
    if expect.is_some_and(|want| want != rooted.identity()) {
        return Err(refusal(
            "ws/identity-changed",
            format!(
                "{} is not the directory that was checked a moment ago",
                root.display()
            ),
            JsonObject::new(),
        ));
    }
    let policy = Policy {
        ignore: policy.ignore.clone(),
        boundary: Boundary::new(&root).with_store_root(&store_root),
    };
    let walked = observe_files(&rooted, &policy)?;
    // The plan refuses these (`ws/nested-vcs`); one added since has files that
    // are in no rescue, and a comparison with the rescue does not see them.
    if let Some(first) = walked.nested_worktrees.first() {
        let reason = format!(
            "{first} is a Git worktree of its own, added since the plan was made; its files \
             are in no rescue. Move or remove it (`git worktree remove`) and retry"
        );
        return Ok(TreeCheck {
            saved: Saved::CannotTell { reason },
            walked,
            held: None,
        });
    }
    if !walked.cannot_tell.is_empty() {
        let reason = format!(
            "{} path(s) could not be read, first {} ({})",
            walked.cannot_tell.len(),
            walked.cannot_tell[0].path,
            walked.cannot_tell[0].code
        );
        return Ok(TreeCheck {
            saved: Saved::CannotTell { reason },
            walked,
            held: None,
        });
    }
    let loaded = saved::load_head_named(&store_root, Some(head));
    let held = match &loaded {
        saved::Loaded::Ready(head) if keep => {
            let (checkpoint, manifest) = head.checkpoint_manifest();
            Some((checkpoint.to_string(), manifest.clone()))
        }
        _ => None,
    };
    let (saved, unreadable) = saved::check(loaded, &rooted, &walked.entries, &policy, 0);
    let saved = if unreadable.is_empty() {
        saved
    } else {
        Saved::CannotTell {
            reason: format!(
                "{} file(s) could not be read to compare with the saved head, first {} ({})",
                unreadable.len(),
                unreadable[0].path,
                unreadable[0].code
            ),
        }
    };
    Ok(TreeCheck {
        saved,
        walked,
        held,
    })
}

/// What reading the objects back proved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ObjectsVerified {
    pub objects: u64,
    pub bytes: u64,
}

fn unverified(why: String, detail: JsonObject) -> CheckpointError {
    refusal("ws/rescue-unverified", why, detail)
}

/// Read back and re-hash every object the checkpoint's files manifest names.
/// `done` carries hashes already proven in this run (a second round only
/// reads what is new). A manifest file without a recorded digest cannot be
/// proven and fails closed.
pub(crate) fn verify_objects(
    store: &Path,
    checkpoint: &str,
    done: &mut HashSet<String>,
) -> Result<ObjectsVerified, CheckpointError> {
    let reader = StoreReader::new(store);
    let manifest = saved::load_manifest(&reader, checkpoint).map_err(|why| {
        unverified(
            format!("the rescue checkpoint's manifest could not be read: {why}"),
            JsonObject::from([("checkpoint", JsonValue::from(checkpoint))]),
        )
    })?;
    let mut todo: Vec<(String, Option<u64>)> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for entry in manifest.entries() {
        let ManifestEntry::File {
            path, hash, size, ..
        } = entry
        else {
            continue;
        };
        let Some(hash) = hash else {
            return Err(unverified(
                format!("{path} has no recorded digest in the rescue manifest"),
                JsonObject::from([("path", JsonValue::from(path.as_str()))]),
            ));
        };
        if !done.contains(hash) && seen.insert(hash.as_str()) {
            todo.push((hash.clone(), *size));
        }
    }
    let paths: StorePaths = checkpoint_format::layout::layout(store);
    let blobs = BlobReader::new(&paths);
    let next = AtomicUsize::new(0);
    let threads = default_threads().clamp(1, 4);
    let results: std::sync::Mutex<Vec<(usize, Result<u64, CheckpointError>)>> =
        std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::SeqCst);
                let Some((hash, size)) = todo.get(index) else {
                    break;
                };
                let outcome = ContentHash::new(hash.clone())
                    .and_then(|content| blobs.read_bytes(&content))
                    .and_then(|bytes| match size {
                        Some(want) if *want != bytes.len() as u64 => Err(unverified(
                            format!(
                                "object {hash} holds {} bytes, the manifest says {want}",
                                bytes.len()
                            ),
                            JsonObject::from([("hash", JsonValue::from(hash.as_str()))]),
                        )),
                        _ => Ok(bytes.len() as u64),
                    });
                results
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push((index, outcome));
            });
        }
    });
    let mut results = results.into_inner().unwrap_or_else(|p| p.into_inner());
    results.sort_by_key(|(index, _)| *index);
    let mut proven = ObjectsVerified::default();
    for (index, outcome) in results {
        match outcome {
            Ok(len) => {
                proven.objects += 1;
                proven.bytes += len;
                done.insert(todo[index].0.clone());
            }
            Err(err) => {
                return Err(unverified(
                    format!(
                        "object {} of the rescue could not be read back intact: {}",
                        todo[index].0, err.message
                    ),
                    JsonObject::from([
                        ("hash", JsonValue::from(todo[index].0.as_str())),
                        ("code", JsonValue::from(err.code)),
                    ]),
                ));
            }
        }
    }
    Ok(proven)
}

/// The marker as read through the tree's own open handle.
pub(crate) fn marker_agrees(tree: &PlatformRootedDir, record: &Record) -> bool {
    matches!(
        read_marker_at(tree),
        Ok(Some(m)) if m.workspace_id == record.workspace_id && m.marker_nonce == record.marker_nonce
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::registry::AdoptRequest;
    use std::path::PathBuf;

    struct World {
        base: PathBuf,
        registry: Registry,
        ident: StoreIdentity,
    }

    impl World {
        fn new(label: &str) -> World {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let base = std::env::temp_dir().join(format!(
                "ckpt-ws-rescue-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(base.join("project")).unwrap();
            let store = base.join("project/.checkpoints");
            checkpoint_store::init_store(&store, "demo", "demo", now_epoch_ms).unwrap();
            // A project save, so the store has the current head ws save needs.
            std::fs::write(base.join("project/README.md"), "the project\n").unwrap();
            let publisher = Publisher::open(&store).unwrap();
            let request = CaptureRequest {
                store_root: Some(store.clone()),
                ..CaptureRequest::default()
            };
            let (payload, _) =
                captured_files_lane_with_notices(&publisher, &base.join("project"), &request)
                    .unwrap();
            let ts = now_iso();
            checkpoint_if_changed(
                &publisher,
                "demo",
                "demo",
                now_epoch_ms,
                &CheckpointArgs {
                    lanes: vec![("files".to_string(), payload)],
                    producer_app: "test",
                    producer_version: "0",
                    ts: &ts,
                    parent: None,
                    head: None,
                    promote: false,
                    source_tree: None,
                    message: None,
                },
            )
            .unwrap();
            World {
                registry: Registry::open(&store),
                ident: StoreIdentity {
                    project_id: "demo".into(),
                    root_id: "demo".into(),
                },
                base,
            }
        }

        fn store(&self) -> PathBuf {
            self.base.join("project/.checkpoints")
        }

        fn workspace(&self, name: &str) -> (Record, PathBuf) {
            let tree = self.base.join(name);
            std::fs::create_dir_all(tree.join("src")).unwrap();
            std::fs::write(tree.join("src/a.rs"), "fn a() {}\n").unwrap();
            std::fs::write(tree.join("b.txt"), "bee\n").unwrap();
            std::fs::write(tree.join(".ckptignore"), "out/\n").unwrap();
            std::fs::create_dir_all(tree.join("out")).unwrap();
            std::fs::write(tree.join("out/junk"), "junk\n").unwrap();
            let adopted = self
                .registry
                .adopt(AdoptRequest {
                    tree: &tree,
                    name: None,
                    project_id: Some("demo"),
                })
                .unwrap();
            (adopted.record, tree)
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.base);
        }
    }

    fn corrupt_everything_under(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                corrupt_everything_under(&path);
            } else {
                let mut bytes = std::fs::read(&path).unwrap();
                if let Some(last) = bytes.last_mut() {
                    *last ^= 0xff;
                }
                let mid = bytes.len() / 2;
                if let Some(byte) = bytes.get_mut(mid) {
                    *byte ^= 0xff;
                }
                std::fs::write(&path, bytes).unwrap();
            }
        }
    }

    #[test]
    fn a_workspace_save_is_tagged_recorded_and_idempotent() {
        let world = World::new("save");
        let (record, tree) = world.workspace("alpha");
        let first = save_workspace(&world.registry, &world.ident, &record, SavedBy::Hand).unwrap();
        assert!(!first.receipt.unchanged);
        assert_eq!(
            first.files, 3,
            "the ignored output and the marker are not saved"
        );
        assert_eq!(first.receipt.head, record.workspace_id);
        assert_eq!(
            first.record.rescue_head.as_deref(),
            Some(record.workspace_id.as_str())
        );
        assert_eq!(
            first.record.base_checkpoint.as_deref(),
            Some(first.receipt.checkpoint_id.as_str())
        );
        assert!(first.record.policy_hash.is_some());

        let head_path = world
            .store()
            .join("heads")
            .join(checkpoint_format::heads::head_filename(&first.receipt.head).unwrap());
        let tagged_bytes = std::fs::read(&head_path).unwrap();
        let tagged_modified = std::fs::metadata(&head_path).unwrap().modified().unwrap();

        let again =
            save_workspace(&world.registry, &world.ident, &first.record, SavedBy::Hand).unwrap();
        assert!(again.receipt.unchanged);
        assert_eq!(again.receipt.checkpoint_id, first.receipt.checkpoint_id);
        assert_eq!(std::fs::read(&head_path).unwrap(), tagged_bytes);
        assert_eq!(
            std::fs::metadata(&head_path).unwrap().modified().unwrap(),
            tagged_modified
        );

        std::fs::write(tree.join("b.txt"), "changed\n").unwrap();
        let third =
            save_workspace(&world.registry, &world.ident, &again.record, SavedBy::Hand).unwrap();
        assert!(!third.receipt.unchanged);
        assert_eq!(
            third.record.base_checkpoint, first.record.base_checkpoint,
            "base is where the line began"
        );
        let policy = policy::resolve(&tree, &world.store()).unwrap();
        let checked =
            check_tree(&world.store(), &tree, &third.receipt.head, None, &policy).unwrap();
        assert!(matches!(checked.saved, Saved::Saved { .. }));
        let mut proven = HashSet::new();
        assert_eq!(
            verify_objects(&world.store(), &third.receipt.checkpoint_id, &mut proven)
                .unwrap()
                .objects,
            3
        );
    }

    #[test]
    fn a_save_refuses_an_unready_record_and_a_store_with_no_project_head() {
        let world = World::new("refuse");
        let (record, _) = world.workspace("alpha");
        let mut busy = record.clone();
        busy.state = crate::registry::STATE_RECLAIMING.to_string();
        let err = save_workspace(&world.registry, &world.ident, &busy, SavedBy::Hand).unwrap_err();
        assert_eq!(err.code, "ws/not-ready");

        let empty =
            std::env::temp_dir().join(format!("ckpt-ws-rescue-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty);
        let _cleanup = checkpoint_testdir::TestDir::adopt(empty.clone());
        checkpoint_store::init_store(&empty, "demo", "demo", now_epoch_ms).unwrap();
        let err = require_project_head(&empty).unwrap_err();
        assert_eq!(err.code, "ws/no-project-head");
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn the_tree_check_sees_every_kind_of_drift_and_the_object_check_reads_everything_back() {
        let world = World::new("verify");
        let (record, tree) = world.workspace("alpha");
        let saved_now =
            save_workspace(&world.registry, &world.ident, &record, SavedBy::Hand).unwrap();
        let head = saved_now.receipt.head.clone();
        let tip = saved_now.receipt.checkpoint_id.clone();
        let policy = policy::resolve(&tree, &world.store()).unwrap();

        let same = check_tree(&world.store(), &tree, &head, None, &policy).unwrap();
        assert!(
            matches!(&same.saved, Saved::Saved { checkpoint, .. } if *checkpoint == tip),
            "{:?}",
            same.saved
        );

        let mut proven = HashSet::new();
        let verified = verify_objects(&world.store(), &tip, &mut proven).unwrap();
        assert_eq!(verified.objects, 3);
        // What was proven is not read twice.
        let again = verify_objects(&world.store(), &tip, &mut proven).unwrap();
        assert_eq!(again.objects, 0);

        // Added, changed and removed files are each drift.
        std::fs::write(tree.join("new.txt"), "n\n").unwrap();
        assert!(matches!(
            check_tree(&world.store(), &tree, &head, None, &policy).unwrap().saved,
            Saved::Unsaved(ref u) if u.added == 1
        ));
        std::fs::remove_file(tree.join("new.txt")).unwrap();
        std::fs::write(tree.join("b.txt"), "BEE\n").unwrap();
        assert!(matches!(
            check_tree(&world.store(), &tree, &head, None, &policy).unwrap().saved,
            Saved::Unsaved(ref u) if u.modified == 1
        ));
        std::fs::write(tree.join("b.txt"), "bee\n").unwrap();
        std::fs::remove_file(tree.join("src/a.rs")).unwrap();
        assert!(matches!(
            check_tree(&world.store(), &tree, &head, None, &policy).unwrap().saved,
            Saved::Unsaved(ref u) if u.removed == 1
        ));
        // Ignored output is not drift.
        std::fs::write(tree.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(tree.join("out/more"), "more junk\n").unwrap();
        assert!(matches!(
            check_tree(&world.store(), &tree, &head, None, &policy)
                .unwrap()
                .saved,
            Saved::Saved { .. }
        ));

        // A directory that is not the one that was checked refuses by identity.
        let other = world.base.join("elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        let wrong = PlatformRootedDir::open(&other).unwrap().identity();
        let err = check_tree(&world.store(), &tree, &head, Some(wrong), &policy)
            .err()
            .unwrap();
        assert_eq!(err.code, "ws/identity-changed");

        // Corruption in the store is found by reading back, never assumed away.
        corrupt_everything_under(&world.store().join("objects"));
        let err = verify_objects(&world.store(), &tip, &mut HashSet::new()).unwrap_err();
        assert_eq!(err.code, "ws/rescue-unverified");
    }
}
