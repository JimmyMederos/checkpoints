use std::path::{Component, Path, PathBuf};

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::error::{refusal, Error};
use checkpoint_reconcile::ScratchMaterializeAuthority;

use super::{ResolvedTarget, TARGET_INSIDE_STORE, TARGET_NOT_EMPTY};
/// Where to rehearse. A non-empty target is
/// REFUSED — the executor deletes what the manifest lacks, so pointing this
/// verb at a directory with anything in it would hand a rehearsal the
/// authority of the real thing. The inside-store refusal is decided on
/// CANONICALIZED paths, not the lexical spelling: a symlinked alias of the
/// store is still the store. The reported `target` keeps the operator's
/// spelling; only the refusal consults the canonical form.
pub(super) fn resolve_target(
    into: Option<&Path>,
    store_root: &Path,
) -> Result<ResolvedTarget, Error> {
    let Some(into) = into else {
        // Exclusive private (0700 on Unix) temporary scratch created through
        // `ScratchMaterializeAuthority::create_fresh` so files restored from a
        // private workspace are never readable by other local users in a
        // shared temp directory, and read-back uses the same held handle.
        let parent_path = lexical_resolve(&std::env::temp_dir())?;
        // N-1: the minted scratch runs the SAME canonicalized inside-store
        // refusal as an operator-named --into. TMPDIR pointed inside the
        // store would otherwise write checkpoint-prove-* INTO the store root
        // — and --keep would leave it there — so "the store is only ever
        // READ" holds for both branches or neither.
        assert_not_inside_store(&parent_path, store_root)?;
        // The temp directory itself may not exist yet (a fresh `TMPDIR`): it
        // is created as before; only the scratch inside it is exclusive.
        std::fs::create_dir_all(&parent_path)?;
        let parent = PlatformRootedDir::open(&parent_path).map_err(Error::Checkpoint)?;
        let (name, authority) =
            ScratchMaterializeAuthority::create_fresh(parent, "checkpoint-prove")
                .map_err(Error::Checkpoint)?;
        let path = parent_path.join(&name);
        return Ok(ResolvedTarget {
            display: path.display().to_string(),
            path,
            temporary: true,
            authority,
        });
    };

    let path = lexical_resolve(into)?;
    let display = path.display().to_string();
    assert_not_inside_store(&path, store_root)?;
    match std::fs::read_dir(&path) {
        Ok(entries) => {
            let mut holds: Vec<String> = Vec::new();
            for entry in entries {
                let entry = entry?;
                holds.push(entry.file_name().to_string_lossy().into_owned());
            }
            if !holds.is_empty() {
                // MUTANT:prove-rehearses-into-an-occupied-directory
                let count = holds.len();
                holds.truncate(5);
                return Err(refusal(
                    TARGET_NOT_EMPTY,
                    format!(
                        "refusing to rehearse into {display}: it holds {count} {} already",
                        if count == 1 { "entry" } else { "entries" }
                    ),
                    JsonObject::from([
                        ("target", JsonValue::from(display.as_str())),
                        (
                            "holds",
                            JsonValue::Array(holds.into_iter().map(JsonValue::from).collect()),
                        ),
                        (
                            "recover",
                            JsonValue::from(
                                "a restore DELETES what the checkpoint does not hold, so this verb only ever writes into an empty directory — omit --into and it uses a temporary one",
                            ),
                        ),
                    ]),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // An ABSENT directory is a target this verb creates
            // (`mkdir -p`); anything else propagates, because a target
            // we cannot read is not a target we may assume is empty. That
            // assumption is the one that deletes a tree.
            std::fs::create_dir_all(&path)?;
        }
        Err(err) => return Err(err.into()),
    }
    let parent_path = path
        .parent()
        .ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "prove target has no parent directory",
            ))
        })?
        .to_path_buf();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "prove target has no final component",
            ))
        })?;
    let parent = PlatformRootedDir::open(&parent_path).map_err(Error::Checkpoint)?;
    let authority =
        ScratchMaterializeAuthority::from_directory(parent, &name).map_err(Error::Checkpoint)?;
    Ok(ResolvedTarget {
        display,
        path,
        temporary: false,
        authority,
    })
}

/// The inside-store refusal, shared by both target branches and decided on
/// CANONICALIZED paths, not the lexical spelling: a symlinked alias of the
/// store is still the store, and a TMPDIR inside the store is still inside
/// it. The reported `target` keeps the operator's (or the minted) spelling;
/// only the refusal consults the canonical form. A lexical escape is not
/// the only way in, so the lexical prefix check runs first and the
/// canonical one follows: the store root exists, the target may not —
/// canonicalize its deepest existing ancestor and re-append the tail (the
/// same check checkpoint-salvage runs on `--dest`).
fn assert_not_inside_store(path: &Path, store_root: &Path) -> Result<(), Error> {
    let store = lexical_resolve(store_root)?;
    let display = path.display().to_string();
    let store_display = store.display().to_string();
    let inside_store = || {
        refusal(
            TARGET_INSIDE_STORE,
            format!("refusing to rehearse into {display}: that is inside the store itself"),
            JsonObject::from([
                ("target", JsonValue::from(display.as_str())),
                ("store", JsonValue::from(store_display.as_str())),
            ]),
        )
    };
    if display == store_display
        || display.starts_with(&format!("{store_display}{}", std::path::MAIN_SEPARATOR))
    {
        return Err(inside_store());
    }
    let store_canonical = std::fs::canonicalize(&store)?;
    let target_canonical = canonicalize_lenient(path)?;
    if target_canonical == store_canonical || target_canonical.starts_with(&store_canonical) {
        return Err(inside_store());
    }
    Ok(())
}

/// `path.resolve(p)`: lexical only (no symlink resolution), relative to the
/// process cwd. Same normalization the CLI's `resolve_store_root` applies.
pub(super) fn lexical_resolve(path: &Path) -> Result<PathBuf, Error> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// `fs.realpath` for a path that may not exist yet: canonicalize the deepest
/// EXISTING ancestor, then re-append the non-existing tail. A middle
/// component that is a dangling symlink cannot be canonicalized (and cannot
/// be written through either); the tail past it is re-appended lexically.
fn canonicalize_lenient(path: &Path) -> Result<PathBuf, Error> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path.to_path_buf();
    loop {
        match std::fs::canonicalize(&cursor) {
            Ok(resolved) => {
                let mut out = resolved;
                for part in tail.iter().rev() {
                    out.push(part);
                }
                return Ok(out);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => match cursor.file_name() {
                Some(name) => {
                    tail.push(name.to_os_string());
                    cursor.pop();
                }
                // The filesystem root itself does not resolve: nothing
                // further to strip, so the error is the answer.
                None => return Err(err.into()),
            },
            Err(err) => return Err(err.into()),
        }
    }
}
