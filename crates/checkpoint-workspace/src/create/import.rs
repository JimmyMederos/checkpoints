//! A git commit's tree as a checkpoint: read with `checkpoint-gitread`,
//! written into the store's CAS, published as an ordinary checkpoint, and
//! remembered by tree id so the next workspace on the same tree imports
//! nothing.
//!
//! # The import
//!
//! Every blob of the tree is read through the in-process reader (verified
//! against its SHA-1 id as it is inflated) and published into the CAS under
//! its SHA-256 address in one batch (an object the store already holds is
//! verified and not written again). The files manifest is built from the
//! tree alone: git's modes become `0o644` / `0o755`, a symlink's blob is its
//! target, a gitlink is not a manifest entry (manifests hold no
//! directories; `ws new` makes the empty directory git makes). The
//! checkpoint is minted by the store's own save prefix (manifests, then the
//! record, under the store lock) and the head [`IMPORT_HEAD`] is created or
//! moved onto it, each import the child of the one before, so every import
//! stays reachable (and collectable by deleting that head).
//!
//! # The cache
//!
//! `cache/git-tree-<tree id>.json` in the store names the checkpoint holding
//! that tree and, per tree row in order, the content address and size the
//! import computed (`contents`), plus a binding digest: SHA-256 over one line
//! per entry `<git mode> <git blob id> <sha256 or link> <size> <path>`. A
//! hit is used only when the digest recomputed from those addresses and the
//! tree as gitread reads it NOW matches and the checkpoint's record still
//! exists (its manifest is not read); anything else (a missing or damaged
//! file, a collected checkpoint, a digest that does not match) is a miss and
//! the tree is imported again. The digest is not a secret: anyone who can
//! write the store can rewrite the entry and its digest together, so it
//! guards against staleness and damage, not forgery. What makes the
//! workspace true is that `ws new` hashes every blob it writes as a git
//! blob and compares it with the id the tree names for that path (HAZARDS
//! H145, H146). The `cache/` member is
//! derived and non-authoritative (STORE-FORMAT §2): deleting it costs one
//! import.

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use checkpoint_format::error::refusal;
use checkpoint_format::{
    canonical_bytes, parse_json_bytes, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};
use checkpoint_gitread::{GitRepo, Oid, TreeRow, MODE_EXEC, MODE_FILE, MODE_GITLINK, MODE_LINK};
use checkpoint_history::StoreReader;
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_reconcile::TreeManifest;
use checkpoint_store::{Publisher, SaveArgs};

/// The head every import is saved on.
pub const IMPORT_HEAD: &str = "git-imports";
/// Schema of the cache file.
pub const CACHE_SCHEMA: i64 = 1;
const CACHE_BUDGET: ByteBudget = ByteBudget {
    role: "git-tree-cache",
    bytes: 64 * 1024 * 1024,
};

/// A commit's tree as gitread read it, judged for the fast path.
#[derive(Debug, Clone)]
pub struct GitTree {
    pub commit: Oid,
    pub tree: Oid,
    /// Every non-directory entry, in index order. Paths are UTF-8 (checked).
    pub rows: Vec<Row>,
    /// Gitlink paths (directories git makes empty), and their commit ids.
    pub gitlinks: Vec<String>,
    pub gitlink_oids: Vec<(String, Oid)>,
    /// `.gitattributes` blobs in the tree, by path.
    pub attributes: Vec<(String, Oid, u32)>,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub path: String,
    pub mode: u32,
    pub oid: Oid,
}

/// Why the tree cannot be written by the fast path (git can still check it
/// out), or a hard refusal.
pub enum TreeVerdict {
    Ok(GitTree),
    Fallback(String),
}

fn segments_hit(path: &str) -> Option<&'static str> {
    for segment in path.split('/') {
        for name in checkpoint_format::layout::VCS_METADATA_NAMES {
            if segment == name {
                return Some(name);
            }
        }
    }
    None
}

/// Read the tree of `commit` and judge it. A tree gitread cannot read is a
/// fallback (git may still read it); one that tracks the workspace marker is
/// refused (registering it would overwrite a tracked file).
pub fn read_tree(repo: &GitRepo, commit: Oid) -> Result<TreeVerdict, CheckpointError> {
    let tree = match repo.commit_tree(&commit) {
        Ok(tree) => tree,
        Err(err) => {
            return Ok(TreeVerdict::Fallback(format!(
                "the commit could not be read in-process ({}: {})",
                err.reason.code(),
                err.detail
            )))
        }
    };
    let mut rows = Vec::new();
    let mut gitlinks = Vec::new();
    let mut gitlink_oids = Vec::new();
    let mut attributes = Vec::new();
    let mut odd: Option<String> = None;
    let walked = repo.visit_tree(&tree, &mut |row: TreeRow| {
        if odd.is_some() {
            return Ok(());
        }
        let Ok(path) = String::from_utf8(row.path) else {
            odd = Some("the tree holds a path that is not UTF-8".to_string());
            return Ok(());
        };
        if checkpoint_fs::validate_rel_path(&path).is_err() {
            odd = Some(format!(
                "the tree holds the path {path:?}, which ckpt does not write"
            ));
            return Ok(());
        }
        if let Some(name) = segments_hit(&path) {
            odd = Some(format!(
                "the tree holds {path:?} inside {name}, which ckpt never writes"
            ));
            return Ok(());
        }
        if path.rsplit('/').next() == Some(".gitattributes") {
            attributes.push((path.clone(), row.oid, row.mode));
        }
        match row.mode {
            MODE_GITLINK => {
                gitlink_oids.push((path.clone(), row.oid));
                gitlinks.push(path);
            }
            MODE_FILE | MODE_EXEC | MODE_LINK => rows.push(Row {
                path,
                mode: row.mode,
                oid: row.oid,
            }),
            other => odd = Some(format!("{path:?} has the git mode {other:o}")),
        }
        Ok(())
    });
    if let Err(err) = walked {
        return Ok(TreeVerdict::Fallback(format!(
            "the tree could not be read in-process ({}: {})",
            err.reason.code(),
            err.detail
        )));
    }
    if let Some(why) = odd {
        return Ok(TreeVerdict::Fallback(why));
    }
    let marker = checkpoint_format::layout::WORKSPACE_MARKER;
    // real-path: rows are tree-relative, spelled as git spells them.
    if rows.iter().any(|r| r.path == marker) || gitlinks.iter().any(|g| g == marker) {
        return Err(refusal(
            "ws/new-marker-tracked",
            format!(
                "commit {} tracks {marker}, the file ckpt keeps at the root of every \
                 workspace; registering a worktree of it would overwrite a tracked file",
                commit.to_hex()
            ),
            JsonObject::new(),
        ));
    }
    Ok(TreeVerdict::Ok(GitTree {
        commit,
        tree,
        rows,
        gitlinks,
        gitlink_oids,
        attributes,
    }))
}

/// A row's content address (`link` for a link) and size, asked by the
/// row's position in `tree.rows`.
type RowContent<'c> = dyn Fn(usize, &Row) -> Option<(&'c str, u64)> + 'c;

/// One binding line per entry; see the module docs.
fn binding<'c>(tree: &GitTree, content: &RowContent<'c>) -> Option<String> {
    use std::fmt::Write;
    let mut text = String::with_capacity(tree.rows.len() * 140);
    for (at, row) in tree.rows.iter().enumerate() {
        let (address, size) = content(at, row)?;
        // `Oid`'s Display is its 40 lowercase hex digits, as `to_hex`.
        let _ = writeln!(
            text,
            "{:o} {} {address} {size} {}",
            row.mode, row.oid, row.path
        );
    }
    for gitlink in &tree.gitlinks {
        text.push_str("160000 - - 0 ");
        text.push_str(gitlink);
        text.push('\n');
    }
    Some(checkpoint_format::sha256_hex(text.as_bytes()))
}

fn cache_rel(tree: &Oid) -> String {
    format!("cache/git-tree-{}.json", tree.to_hex())
}

/// The checkpoint already holding `tree`, when the cache names one that
/// still exists and whose recorded content addresses bind to the tree as it
/// is read now; with the manifest to write it from.
///
/// The cache keeps, per tree row in order, only the content address and
/// size (`<sha256> <size>` for a file, `L` for a link); paths, modes and
/// blob ids come from the tree itself, and the binding digest over both
/// (computed by the import from the bytes it read) must match. A link's
/// target is read from the repository again (its id is checked there).
pub fn lookup(store: &Path, repo: &GitRepo, tree: &GitTree) -> Option<(String, TreeManifest)> {
    let authority = PlatformRootedDir::open(store).ok()?;
    let bytes = authority
        .read_file_bounded(&cache_rel(&tree.tree), CACHE_BUDGET)
        .ok()??;
    let doc = parse_json_bytes(&bytes).ok()?;
    let doc = doc.as_object()?;
    if doc.get("schema").and_then(JsonValue::as_int) != Some(CACHE_SCHEMA)
        || doc.get("tree").and_then(JsonValue::as_str) != Some(tree.tree.to_hex().as_str())
    {
        return None;
    }
    let checkpoint = doc
        .get("checkpoint")
        .and_then(JsonValue::as_str)?
        .to_string();
    let want = doc.get("binding").and_then(JsonValue::as_str)?;
    let contents = doc.get("contents").and_then(JsonValue::as_str)?;
    let lines: Vec<&str> = contents.split_terminator('\n').collect();
    if lines.len() != tree.rows.len() {
        return None;
    }
    // Per row, in order: the content address and size the binding names.
    let mut parsed: Vec<(&str, u64)> = Vec::with_capacity(lines.len());
    let mut entries = Vec::with_capacity(lines.len());
    for (row, line) in tree.rows.iter().zip(&lines) {
        if row.mode == MODE_LINK {
            if *line != "L" {
                return None;
            }
            let target = String::from_utf8(repo.read_blob(&row.oid).ok()?).ok()?;
            parsed.push(("link", target.len() as u64));
            entries.push(ManifestEntry::Link {
                path: row.path.clone(),
                target,
            });
            continue;
        }
        let (hash, size) = line.split_once(' ')?;
        let size: u64 = size.parse().ok()?;
        if hash.len() != 64 || !hash.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        parsed.push((hash, size));
        entries.push(ManifestEntry::File {
            path: row.path.clone(),
            hash: Some(hash.to_string()),
            size: Some(size),
            mode: Some(manifest_mode(row.mode)),
        });
    }
    let got = binding(tree, &|at, _| parsed.get(at).copied())?;
    if got != want {
        return None;
    }
    // The checkpoint itself must still be there (a collected one is a miss;
    // its objects may be gone too).
    let reader = StoreReader::new(store);
    reader
        .records
        .read(&checkpoint_format::RecordId::new(checkpoint.as_str()).ok()?)
        .ok()?;
    entries.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a.path(), b.path()));
    let manifest = TreeManifest::new(None, Vec::new(), None, entries).ok()?;
    Some((checkpoint, manifest))
}

/// Drop the cache entry of `tree` (best effort): the next lookup misses.
pub fn forget(store: &Path, tree: &GitTree) {
    if let Ok(authority) = PlatformRootedDir::open(store) {
        let _ = authority.remove_entry(&cache_rel(&tree.tree));
    }
}

/// The manifest mode for a git mode (the checkpoint is umask-independent;
/// `ws new` applies the umask when it writes, as git does).
pub fn manifest_mode(git_mode: u32) -> u32 {
    if git_mode == MODE_EXEC {
        0o755
    } else {
        0o644
    }
}

/// Blob bytes read but not yet published, at most (one larger blob runs
/// alone).
const IMPORT_BYTES_IN_FLIGHT: u64 = 256 * 1024 * 1024;

type BlobRead = std::result::Result<(Vec<u8>, String), checkpoint_gitread::CannotTell>;

/// Read every row's blob (and its SHA-256) on a few threads, each with its
/// own reader of the repository at `project_root`, handing each to `consume`
/// on this thread as it arrives (any order). The first error `consume`
/// returns stops the readers. Bytes waiting for `consume` are bounded.
fn read_blobs(
    project_root: &Path,
    rows: &[Row],
    consume: &mut dyn FnMut(usize, BlobRead) -> Result<(), CheckpointError>,
) -> Result<(), CheckpointError> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 8)
        .min(rows.len().max(1));
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let in_flight = (Mutex::new(0u64), Condvar::new());
    let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, BlobRead)>(256);
    std::thread::scope(|scope| -> Result<(), CheckpointError> {
        for _ in 0..threads {
            let tx = tx.clone();
            let (next, stop, in_flight) = (&next, &stop, &in_flight);
            scope.spawn(move || {
                let opened = PlatformRootedDir::open(project_root)
                    .map_err(|e| {
                        checkpoint_gitread::CannotTell::new(
                            checkpoint_gitread::Reason::Io,
                            e.message,
                        )
                    })
                    .and_then(|root| GitRepo::open_following_alternates(&root, super::limits()));
                let repo = match opened {
                    Ok(repo) => repo,
                    Err(err) => {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index < rows.len() {
                            let _ = tx.send((index, Err(err)));
                        }
                        return;
                    }
                };
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(row) = rows.get(index) else {
                        return;
                    };
                    let read = repo.read_blob(&row.oid).map(|bytes| {
                        let sha = checkpoint_format::sha256_hex(&bytes);
                        (bytes, sha)
                    });
                    let size = read.as_ref().map_or(0, |(b, _)| b.len() as u64);
                    {
                        let (held, wake) = in_flight;
                        let mut held = held.lock().unwrap_or_else(|p| p.into_inner());
                        while *held > 0
                            && *held + size > IMPORT_BYTES_IN_FLIGHT
                            && !stop.load(Ordering::Relaxed)
                        {
                            held = wake.wait(held).unwrap_or_else(|p| p.into_inner());
                        }
                        *held += size;
                    }
                    if tx.send((index, read)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        let mut outcome = Ok(());
        let mut seen = 0usize;
        for (index, read) in rx.iter() {
            let size = read.as_ref().map_or(0, |(b, _)| b.len() as u64);
            if outcome.is_ok() {
                outcome = consume(index, read);
                if outcome.is_err() {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            seen += 1;
            let (held, wake) = &in_flight;
            *held.lock().unwrap_or_else(|p| p.into_inner()) -= size;
            wake.notify_all();
        }
        outcome?;
        if seen != rows.len() {
            return Err(refusal(
                "ws/new-import-failed",
                "a blob reader stopped before every blob was read",
                JsonObject::new(),
            ));
        }
        Ok(())
    })
}

/// What an import did.
#[derive(Debug, Clone, Default)]
pub struct Imported {
    pub checkpoint: String,
    pub files: u64,
    pub links: u64,
    pub bytes: u64,
    pub elapsed_ms: u64,
}

/// An import whose objects are in the store (durable) and whose record is
/// not written yet: [`publish`] writes it.
pub struct Prepared {
    pub manifest: TreeManifest,
    /// The tree imported.
    pub tree: GitTree,
    payload: JsonValue,
    content: HashMap<String, (String, u64)>,
    pub report: Imported,
    started: Instant,
    now: String,
}

/// Import `tree` into the store: [`import_blobs`] then [`publish`].
pub fn import(
    store: &Path,
    project_id: &str,
    root_id: &str,
    project_root: &Path,
    tree: &GitTree,
) -> Result<(Imported, TreeManifest), CheckpointError> {
    let prepared = import_blobs(store, root_id, project_root, tree)?;
    let manifest = prepared.manifest.clone();
    let report = publish(store, project_id, root_id, prepared, &mut |_| Ok(()))?;
    Ok((report, manifest))
}

/// Every blob of `tree` into the store's CAS (one batch, durable before
/// this returns), and the files manifest that names them.
pub fn import_blobs(
    store: &Path,
    root_id: &str,
    project_root: &Path,
    tree: &GitTree,
) -> Result<Prepared, CheckpointError> {
    let started = Instant::now();
    let publisher = Publisher::open(store)?;
    let gitread_err = |row: &Row, err: checkpoint_gitread::CannotTell| {
        refusal(
            "ws/new-import-failed",
            format!(
                "{} could not be read from the repository ({}: {})",
                row.path,
                err.reason.code(),
                err.detail
            ),
            JsonObject::from([("path", JsonValue::from(row.path.as_str()))]),
        )
    };
    let mut entries: Vec<(String, JsonObject)> = Vec::with_capacity(tree.rows.len());
    let mut content: HashMap<String, (String, u64)> = HashMap::with_capacity(tree.rows.len());
    let mut report = Imported::default();
    publisher.with_batch(|batch| {
        read_blobs(project_root, &tree.rows, &mut |index, read| {
            let row = &tree.rows[index];
            let (bytes, sha256) = read.map_err(|e| gitread_err(row, e))?;
            if row.mode == MODE_LINK {
                let target = String::from_utf8(bytes).map_err(|_| {
                    refusal(
                        "ws/new-import-failed",
                        format!("the link {} has a target that is not UTF-8", row.path),
                        JsonObject::new(),
                    )
                })?;
                content.insert(row.path.clone(), ("link".to_string(), target.len() as u64));
                entries.push((
                    row.path.clone(),
                    JsonObject::from([
                        ("path", JsonValue::from(row.path.as_str())),
                        ("kind", JsonValue::from("link")),
                        ("target", JsonValue::from(target)),
                    ]),
                ));
                report.links += 1;
                return Ok(());
            }
            let receipt = batch.publish_bytes_prehashed("files", &bytes, &sha256)?;
            let hash = receipt.hash.into_string();
            let size = bytes.len() as u64;
            report.files += 1;
            report.bytes += size;
            content.insert(row.path.clone(), (hash.clone(), size));
            entries.push((
                row.path.clone(),
                JsonObject::from([
                    ("path", JsonValue::from(row.path.as_str())),
                    ("kind", JsonValue::from("file")),
                    ("size", JsonValue::Int(size as i64)),
                    ("hash", JsonValue::from(hash)),
                    ("mode", JsonValue::Int(i64::from(manifest_mode(row.mode)))),
                ]),
            ));
            Ok(())
        })
    })?;
    entries.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(&a.0, &b.0));
    let now = crate::registry::now_iso();
    let mut payload = JsonObject::new();
    payload.set("root_id", JsonValue::from(root_id));
    payload.set("captured_at", JsonValue::from(now.as_str()));
    payload.set(
        "ignore",
        JsonValue::Object(JsonObject::from([
            ("source", JsonValue::Null),
            ("patterns", JsonValue::Array(Vec::new())),
        ])),
    );
    payload.set(
        "entries",
        JsonValue::Array(
            entries
                .into_iter()
                .map(|(_, o)| JsonValue::Object(o))
                .collect(),
        ),
    );
    payload.set("skipped", JsonValue::Array(Vec::new()));
    let payload = JsonValue::Object(payload);
    let manifest = TreeManifest::from_payload(&payload)?;
    Ok(Prepared {
        manifest,
        tree: tree.clone(),
        payload,
        content,
        report,
        started,
        now,
    })
}

/// Write the record of a prepared import and move [`IMPORT_HEAD`] onto it,
/// under one store lock, then `then` (with the record's id) in the same
/// turn; then the cache entry. Returns what the import did.
pub fn publish(
    store: &Path,
    project_id: &str,
    root_id: &str,
    prepared: Prepared,
    then: &mut dyn FnMut(&str) -> Result<(), CheckpointError>,
) -> Result<Imported, CheckpointError> {
    let Prepared {
        payload,
        content,
        mut report,
        started,
        now,
        tree,
        ..
    } = prepared;
    let tree = &tree;
    let publisher = Publisher::open(store)?;

    // The record: the store's own save prefix (manifests, then the record)
    // and the move of the import head, under one store lock, each import the
    // child of the one before. No journal row, no current-head change.
    let message = format!(
        "git tree {} (commit {}), imported by ws new",
        tree.tree.to_hex(),
        tree.commit.to_hex()
    );
    let saved = checkpoint_store::save_onto_internal_head(
        &publisher,
        project_id,
        root_id,
        &SaveArgs {
            lanes: vec![("files".to_string(), payload)],
            producer_app: "checkpoint",
            producer_version: env!("CARGO_PKG_VERSION"),
            ts: &now,
            parent: None,
            source_tree: None,
            message: Some(&message),
        },
        IMPORT_HEAD,
        "ws-new-import",
        then,
    )?;
    let id = saved.record.id().to_string();
    // The cache entry last: until it is written, the next run imports again
    // (and finds every object already stored).
    if let Some(digest) = binding(tree, &|_, row| {
        content
            .get(&row.path)
            .map(|(address, size)| (address.as_str(), *size))
    }) {
        let mut contents = String::with_capacity(tree.rows.len() * 72);
        for row in &tree.rows {
            match content.get(&row.path) {
                Some((address, _)) if address == "link" => contents.push_str("L\n"),
                Some((address, size)) => contents.push_str(&format!("{address} {size}\n")),
                None => contents.push_str("?\n"),
            }
        }
        let doc = JsonValue::Object(JsonObject::from([
            ("contents", JsonValue::from(contents)),
            ("schema", JsonValue::Int(CACHE_SCHEMA)),
            ("kind", JsonValue::from("git-tree-import")),
            ("tree", JsonValue::from(tree.tree.to_hex())),
            ("commit", JsonValue::from(tree.commit.to_hex())),
            ("checkpoint", JsonValue::from(id.as_str())),
            ("binding", JsonValue::from(digest)),
            ("imported_at", JsonValue::from(now.as_str())),
        ]));
        let mut bytes = canonical_bytes(&doc)?;
        bytes.push(b'\n');
        let authority = PlatformRootedDir::open(store)?;
        authority.ensure_dir_all("cache")?;
        authority.durable_write(&cache_rel(&tree.tree), &bytes, PublishOptions::ATOMIC_ONLY)?;
    }
    report.checkpoint = id;
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The binding is part of every cache file already written: a change
    /// to its text would turn every cached import into a miss.
    #[test]
    fn the_binding_text_is_stable() {
        let oid = |b: u8| Oid([b; 20]);
        let tree = GitTree {
            commit: oid(0),
            tree: oid(0),
            rows: vec![
                Row {
                    path: "a.txt".into(),
                    mode: MODE_FILE,
                    oid: oid(0xab),
                },
                Row {
                    path: "l".into(),
                    mode: MODE_LINK,
                    oid: oid(0xef),
                },
                Row {
                    path: "x/y".into(),
                    mode: MODE_EXEC,
                    oid: oid(0x01),
                },
            ],
            gitlinks: vec!["sub".into()],
            gitlink_oids: Vec::new(),
            attributes: Vec::new(),
        };
        let cd = "cd".repeat(32);
        let two_three = "23".repeat(32);
        let content = [(cd.as_str(), 12), ("link", 5), (two_three.as_str(), 0)];
        // sha256 of "100644 abab..ab cdcd..cd 12 a.txt\n120000 efef..ef link 5 l\n
        // 100755 0101..01 2323..23 0 x/y\n160000 - - 0 sub\n".
        assert_eq!(
            binding(&tree, &|at, _| Some(content[at])).as_deref(),
            Some("da112e60aa52c4a4e2240811ee2b71cab679cac98781ef71482ac0b81dfefc54")
        );
        assert_eq!(binding(&tree, &|_, _| None), None);
    }
}
