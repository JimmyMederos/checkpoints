//! Recover a verified output archive as a new directory. Neither Git nor
//! the original worktree is needed. The only output path comes from the
//! caller. A manifest describes relative names, never executable commands.
use super::*;
use checkpoint_format::{canonical_bytes, parse_json_bytes};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Component;

pub(super) const ARCHIVES: ByteBudget = ByteBudget::custom("output archives", 4096);

fn invalid() -> CliError {
    error(
        "cleanup/archive-invalid",
        "missing, damaged or unsupported output archive",
    )
}

fn directory(path: &Path) -> Result<PlatformRootedDir, CliError> {
    let mut held = PlatformRootedDir::open(if path.is_absolute() {
        Path::new("/")
    } else {
        Path::new(".")
    })?;
    for part in path.components() {
        match part {
            Component::Normal(name) => {
                held = held.open_child_root(name.to_str().ok_or_else(invalid)?)?
            }
            Component::RootDir | Component::CurDir => (),
            _ => {
                return Err(error(
                    "cleanup/archive-path",
                    "use paths without parent-directory components",
                ))
            }
        }
    }
    Ok(held)
}

// A replaced archive must not turn recovery into reading a link, special
// file or another user's file. Bound both stored and decompressed sizes.
fn read(root: &PlatformRootedDir, name: &str, limit: u64) -> Result<Vec<u8>, CliError> {
    let file = root.open_regular_file(name)?.ok_or_else(invalid)?;
    let meta = file.metadata()?;
    if meta.len() > limit
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || Some(meta.uid()) != checkpoint_fs::account::effective_uid()
    {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(invalid());
    }
    Ok(bytes)
}

pub(super) struct Entry {
    pub source: String,
    gzip: String,
    pub hash: String,
    size: u64,
    mode: u32,
    detected: bool,
}
pub(super) struct Manifest {
    pub worktree: String,
    pub files: Vec<Entry>,
}

fn manifest(root: &PlatformRootedDir) -> Result<Manifest, CliError> {
    bounded_manifest(root, ByteBudget::STORE_CONFIG.bytes)
}

pub(super) fn bounded_manifest(root: &PlatformRootedDir, limit: u64) -> Result<Manifest, CliError> {
    let raw = read(
        root,
        "manifest.json",
        limit.min(ByteBudget::STORE_CONFIG.bytes),
    )?;
    let value = parse_json_bytes(&raw).map_err(|_| invalid())?;
    if canonical_bytes(&value)? != raw {
        return Err(invalid());
    }
    let doc = value.as_object().ok_or_else(invalid)?;
    let absolute = |k| {
        doc.get(k)
            .and_then(Value::as_str)
            .filter(|p| p.len() <= 4096 && Path::new(p).is_absolute() && !p.contains('\0'))
    };
    let worktree = absolute("worktree").ok_or_else(invalid)?.to_owned();
    let list = doc
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let detected = match doc.get("schema").and_then(Value::as_int) {
        Some(1) => false,
        Some(2) => true,
        _ => return Err(invalid()),
    };
    if absolute("directory").is_none() || !(1..=32).contains(&list.len()) {
        return Err(invalid());
    }
    let mut seen = BTreeSet::new();
    let mut files = Vec::new();
    for row in list {
        let file = row.as_object().ok_or_else(invalid)?;
        let field = |k| file.get(k).and_then(Value::as_str).ok_or_else(invalid);
        let source = field("source")?;
        let gzip = field("gzip")?;
        let hash = field("sha256")?;
        let size = file
            .get("original_bytes")
            .and_then(Value::as_int)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(invalid)?;
        let bits = field("mode")?;
        let mode = u32::from_str_radix(bits, 8).map_err(|_| invalid())?;
        let valid = if detected {
            inventory::archive::detected::valid_path(source, size, mode)
                && gzip == inventory::archive::detected::member_name(source)
        } else {
            inventory::archive::valid_output(source, size, mode) && gzip == format!("{source}.gz")
        };
        if !valid
            || !seen.insert(source)
            || bits != format!("{mode:04o}")
            || hash.len() != 64
            || !hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(invalid());
        }
        files.push(Entry {
            source: source.into(),
            gzip: gzip.into(),
            hash: hash.into(),
            size,
            mode,
            detected,
        });
    }
    Ok(Manifest { worktree, files })
}

fn private(dir: &PlatformRootedDir) -> Result<(), CliError> {
    let (uid, mode) = dir.owner_and_mode()?;
    if Some(uid) != checkpoint_fs::account::effective_uid() || mode & 0o077 != 0 {
        return Err(error(
            "cleanup/archive-private",
            "use an archive directory owned by you and private to your account",
        ));
    }
    Ok(())
}

type Tree = checkpoint_fs::FreshTree<checkpoint_fs::PlatformDir>;

fn member(source: &PlatformRootedDir, file: &Entry) -> Result<Vec<u8>, CliError> {
    let packed = read(source, &file.gzip, file.size)?;
    Ok(inventory::archive::unpack_member(
        packed,
        file.size,
        &file.hash,
        file.detected,
    )?)
}

pub(super) fn one(path: &Path, file: &Entry) -> Result<Vec<u8>, CliError> {
    let mut source = directory(path)?;
    private(&source)?;
    source.refuse_mount_crossing();
    member(&source, file)
}

fn verify(tree: &Tree, path: &str, size: u64, hash: &str) -> Result<(), CliError> {
    let budget = ByteBudget::custom("recovered file", size);
    if !tree
        .root()
        .hash_file_streaming(path, budget)?
        .is_some_and(|(_, actual)| actual == hash)
    {
        return Err(error(
            "cleanup/archive-verify",
            "the restored file did not match its receipt",
        ));
    }
    Ok(())
}

fn place(source: &PlatformRootedDir, files: &[Entry], out: &Path) -> Result<(), CliError> {
    publish(
        source,
        out,
        files.iter().map(|f| f.source.as_str()),
        |tree| {
            for file in files {
                let bytes = member(source, file)?;
                tree.create_dirs(
                    file.source
                        .match_indices('/')
                        .map(|(end, _)| &file.source[..end]),
                )?;
                tree.write_file(&file.source, &bytes, Some(file.mode), true)?;
                drop(bytes);
                verify(tree, &file.source, file.size, &file.hash)?;
            }
            Ok(())
        },
    )
}

// Single-file recovery uses the identical private staging, read-back and
// no-replace publication as a whole archive. A copy is data, never executable.
pub(super) fn place_one(
    source: &Path,
    out: &Path,
    path: &str,
    bytes: &[u8],
    hash: &str,
) -> Result<(), CliError> {
    checkpoint_fs::validate_rel_path(path)?;
    publish(&directory(source)?, out, [path].into_iter(), |tree| {
        let policy =
            checkpoint_reconcile::ReconcilePolicy::default().for_destination(tree.name_semantics());
        if policy.boundary_for(path).is_some() {
            return Err(error(
                "find/protected",
                "cannot recover a protected metadata path",
            ));
        }
        tree.create_dirs(path.match_indices('/').map(|(end, _)| &path[..end]))?;
        tree.write_file(path, bytes, Some(0o600), true)?;
        verify(tree, path, bytes.len() as u64, hash)
    })
}

fn publish<'a>(
    source: &PlatformRootedDir,
    out: &Path,
    paths: impl Iterator<Item = &'a str>,
    write: impl FnOnce(&mut Tree) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let name = out
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| error("cli/usage", "give a fresh destination name"))?;
    let parent_path = out.parent().expect("destination has a name");
    let mut parent = directory(parent_path)?;
    parent.refuse_mount_crossing();
    let (uid, mode) = parent.owner_and_mode()?;
    // Same parent trust rules as materialize. A sticky /tmp is fine.
    if (uid != 0 && Some(uid) != checkpoint_fs::account::effective_uid())
        || (mode & 0o002 != 0 && mode & 0o1000 == 0)
        || parent.is_same_directory(source)?
        || parent.has_ancestor(source.identity())? != Some(false)
        || std::env::current_dir()?
            .join(out)
            .components()
            .any(|p| matches!(p.as_os_str().to_str(), Some(".git" | DEFAULT_STORE_DIR)))
    {
        return Err(error(
            "cleanup/archive-parent",
            "choose a trusted destination outside the archive and repository metadata",
        ));
    }
    if parent.metadata(name)?.is_some() {
        return Err(error(
            "cleanup/archive-exists",
            "the destination already exists. Choose a fresh directory",
        ));
    }

    // Build privately and publish all members in a single no-replace rename.
    // Discard only our staging on failure, even if the last file is bad.
    let (scratch, stage) = parent.create_private_dir(".ckpt-recover")?;
    let result = (|| {
        let mut tree = stage.create_fresh_tree("tree")?;
        let build = (|| {
            stage.chmod_dir("tree", 0o700)?.ok_or_else(invalid)?;
            private(tree.root())?;
            write(&mut tree)?;
            if !tree.sync_directories()? || !parent.is_same_directory(&directory(parent_path)?)? {
                return Err(error(
                    "cleanup/archive-place",
                    "unable to sync the tree or confirm its parent",
                ));
            }
            stage.rename_noreplace_into("tree", &parent, name)?;
            Ok(())
        })();
        if build.is_err() {
            tree.discard(paths)?;
            stage.remove_empty_dir("tree")?;
        }
        build
    })();
    let cleaned = parent.remove_empty_dir(&scratch);
    result?;
    if !matches!(parent.sync_held_directory(), Ok(true)) {
        return Err(error(
            "cleanup/archive-sync",
            "recovered copies placed but the destination could not be synced",
        ));
    }
    if cleaned.is_err() {
        return Err(error(
            "cleanup/archive-staging",
            format!("recovered copies placed. Inspect leftover staging directory {scratch:?}"),
        ));
    }
    Ok(())
}

pub(super) fn run(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
    args: &[String],
) -> Result<i32, CliError> {
    let [from, to] = args else {
        return Err(error(
            "cli/usage",
            "use ckpt cleanup recover <archive-dir> <new-dir>",
        ));
    };
    if from.is_empty() || to.is_empty() {
        return Err(error(
            "cli/usage",
            "the archive and destination paths must be nonempty",
        ));
    }
    let mut source = directory(Path::new(from))?;
    private(&source)?;
    source.refuse_mount_crossing();
    let receipt = manifest(&source)?;
    place(&source, &receipt.files, Path::new(to))?;
    let files = receipt.files.len();
    let doc = JsonObject::from([
        ("schema", Value::Int(1)),
        ("action", "recover".into()),
        ("archive", from.as_str().into()),
        ("destination", to.as_str().into()),
        ("worktree", receipt.worktree.into()),
        ("files", view::number(files as u64)),
        (
            "original_bytes",
            view::number(receipt.files.iter().map(|e| e.size).sum()),
        ),
    ]);
    let line = format!("Recovered {files} verified artifacts under {to:?}. Archive kept. Only run copies you trust.");
    emit(parsed, &Value::Object(doc), &[line], stdout)?;
    Ok(0)
}

pub(super) fn recovery_command(o: &mut JsonObject, lines: &mut Vec<String>, path: &Path) {
    if let Some(folder) = path.to_str() {
        view::command(
            o,
            lines,
            "recovery_argv",
            &["ckpt", "cleanup", "recover", folder, "./ckpt-recovered"],
        );
    }
}

// Only inspect receipts for history. Gzip copies are verified on recovery.
pub(super) fn history(
    path: &Path,
    query: Option<&str>,
    lines: &mut Vec<String>,
) -> Result<(Value, bool), CliError> {
    let mut rows = Vec::new();
    let mut incomplete = false;
    visit(path, |path, receipt| {
        let archive = path.to_str().ok_or_else(invalid)?;
        let mut row = JsonObject::from([("directory", archive.into())]);
        if let Ok(receipt) = receipt {
            if query.is_some_and(|q| {
                !archive.to_lowercase().contains(q) && !receipt.worktree.to_lowercase().contains(q)
            }) {
                return Ok(());
            }
            lines.push(format!(
                "  Output archive for {:?}  ·  {} files, copies unchecked",
                receipt.worktree,
                receipt.files.len()
            ));
            row.set("worktree", receipt.worktree.into());
            row.set("files", view::number(receipt.files.len() as u64));
            row.set("verification", "not_checked".into());
            recovery_command(&mut row, lines, path);
        } else {
            lines.push(format!(
                "  Incomplete or unreadable archive {path:?}. Inspect the files before recovery."
            ));
            incomplete = true;
            row.set("verification", "unreadable".into());
        }
        rows.push(Value::Object(row));
        Ok(())
    })?;
    Ok((Value::Array(rows), incomplete))
}

pub(super) fn visit(
    path: &Path,
    mut visitor: impl FnMut(&Path, Result<Manifest, CliError>) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let folder = directory(path)?;
    private(&folder)?;
    let mut entries = folder.walk_list(&folder.walk_root()?, "", ARCHIVES)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    for item in entries {
        let name = item.name.to_str().ok_or_else(invalid)?;
        let path = path.join(name);
        let receipt = folder
            .open_private_child_root_no_xdev(name)
            .map_err(CliError::from)
            .and_then(|mut dir| {
                dir.refuse_mount_crossing();
                manifest(&dir)
            });
        visitor(&path, receipt)?;
    }
    Ok(())
}
