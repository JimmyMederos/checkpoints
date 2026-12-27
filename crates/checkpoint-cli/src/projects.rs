//! A list of projects for cleanup discovery. Registration owns no workspace,
//! starts no timer and needs no checkpoint store. Only add/remove write.
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{canonical_bytes, parse_json_bytes, JsonObject, JsonValue};
use checkpoint_fs::{
    lexical_resolve, ntfs::same_path, ByteBudget, PlatformRootedDir, PublishOptions,
};
use checkpoint_workspace::protect::{self, Project};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::CliError;

const DIR: &str = "ckpt";
pub(crate) const FILE: &str = "projects.json";
const SCHEMA: i64 = 1;

fn fail(code: &'static str, message: impl Into<String>) -> CliError {
    refusal(code, message.into(), JsonObject::new()).into()
}

pub(crate) fn state_dir() -> Option<PathBuf> {
    let absolute = |var| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".local/state")))
        .map(|dir| dir.join(DIR))
}

#[derive(PartialEq, Eq)]
struct Entry {
    path: String,
    identity: String,
}

pub(crate) fn identity(dir: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{dir:?}: {e}"))?;
    if !meta.is_dir() {
        return Err(format!("{dir:?} is no longer a directory"));
    }
    let mut id = format!("{}:{}", meta.dev(), meta.ino());
    if let Some(born) = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
    {
        id.push_str(&format!(":{}", born.as_nanos()));
    }
    Ok(id)
}

impl Entry {
    /// Find the main worktree even when the user named a linked tree. A
    /// bare repository has no main folder in which to discover the store.
    fn locate(path: &str) -> Result<Self, String> {
        if path.is_empty() {
            return Err("expected a Git project directory".into());
        }
        let at = Path::new(path);
        let (common, _) = protect::repository(at)
            .map_err(|e| e.message)?
            .ok_or_else(|| format!("{path:?} is outside a Git repository"))?;
        let dir = common
            .parent()
            .filter(|dir| dir.join(".git") == common && protect::top(dir).as_deref() == Some(*dir))
            .ok_or_else(|| format!("{path:?} needs a main Git worktree with a .git directory"))?;
        let path = dir
            .to_str()
            .ok_or("the main worktree path is not UTF-8")?
            .to_owned();
        Ok(Self {
            path,
            identity: format!("{}/{}", identity(dir)?, identity(&common)?),
        })
    }

    fn project(&self) -> Project {
        let dir = PathBuf::from(&self.path);
        Project {
            common: dir.join(".git"),
            dir,
        }
    }

    fn current(&self) -> Result<Project, String> {
        if Self::locate(&self.path)? != *self {
            return Err("the registered repository changed. Inspect it, then remove and add the project again".into());
        }
        Ok(self.project())
    }
}

pub(crate) fn open(dir: &Path) -> Result<PlatformRootedDir, CliError> {
    // The user may relocate the XDG base. Never follow a link at our
    // directory or file into a project.
    let root = PlatformRootedDir::open(dir.parent().expect("state folder has a parent"))?
        .open_child_root(DIR)?;
    let (owner, mode) = root.owner_and_mode()?;
    if Some(owner) != checkpoint_fs::account::effective_uid() || mode & 0o077 != 0 {
        return Err(fail(
            "projects/not-private",
            format!("{dir:?} must be owned by you and private (mode 0700)"),
        ));
    }
    Ok(root)
}

fn load(root: &PlatformRootedDir) -> Result<Vec<Entry>, CliError> {
    let Some(bytes) = root.read_file_bounded(FILE, ByteBudget::STORE_CONFIG)? else {
        return Ok(Vec::new());
    };
    let invalid = || {
        fail(
            "projects/invalid-catalog",
            "projects.json is damaged or unsupported. The file was left alone",
        )
    };
    let value = parse_json_bytes(&bytes).map_err(|_| invalid())?;
    let doc = value.as_object().ok_or_else(invalid)?;
    if doc.get("schema").and_then(JsonValue::as_int) != Some(SCHEMA) {
        return Err(invalid());
    }
    let rows = doc
        .get("projects")
        .and_then(JsonValue::as_array)
        .ok_or_else(invalid)?;
    let mut identities = BTreeSet::new();
    let mut paths = BTreeSet::new();
    rows.iter()
        .map(|row| {
            let obj = row.as_object().ok_or_else(invalid)?;
            let field = |key| {
                obj.get(key)
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(invalid)
            };
            let path = field("path")?;
            let identity = field("identity")?;
            if !Path::new(path).is_absolute() || !paths.insert(path) || !identities.insert(identity)
            {
                return Err(invalid());
            }
            Ok(Entry {
                path: path.into(),
                identity: identity.into(),
            })
        })
        .collect()
}

fn read() -> Result<Vec<Entry>, CliError> {
    let Some(path) = state_dir() else {
        return Ok(Vec::new());
    };
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
        Ok(_) => load(&open(&path)?),
    }
}

fn save(root: &PlatformRootedDir, entries: &[Entry]) -> Result<(), CliError> {
    let rows = entries
        .iter()
        .map(|e| {
            JsonValue::from(JsonObject::from([
                ("path", JsonValue::from(e.path.as_str())),
                ("identity", JsonValue::from(e.identity.as_str())),
            ]))
        })
        .collect();
    let doc = JsonObject::from([
        ("schema", SCHEMA.into()),
        ("projects", JsonValue::Array(rows)),
    ]);
    let bytes = canonical_bytes(&doc.into())?;
    if bytes.len() as u64 > ByteBudget::STORE_CONFIG.bytes {
        return Err(fail(
            "projects/too-large",
            "too many paths to fit in projects.json",
        ));
    }
    root.durable_write_with_mode(FILE, &bytes, 0o600, PublishOptions::DURABLE)?;
    Ok(())
}

pub(crate) type Root = (String, Result<Project, String>);

fn registered(entries: Vec<Entry>) -> Vec<Root> {
    entries
        .into_iter()
        .map(|e| {
            let result = e.current();
            (e.path, result)
        })
        .collect()
}

/// Scope a policy to one exact, currently registered main directory. Do
/// not open unrelated repositories on another disk to validate this one.
pub(crate) fn registered_project(path: &Path) -> Result<Project, CliError> {
    read()?.into_iter()
        .find(|e| same_path(Path::new(&e.path),path))
        .and_then(|e| e.current().ok())
        .ok_or_else(|| fail("cleanup/not-registered", format!("use a current registered main checkout. Confirm {path:?} with ckpt projects list")))
}

/// Status compares this private catalog without opening any repository.
pub(crate) fn catalog_key(root: &PlatformRootedDir) -> Result<String, CliError> {
    let bytes = root
        .read_file_bounded(FILE, ByteBudget::STORE_CONFIG)?
        .ok_or_else(|| {
            fail(
                "cleanup/no-projects",
                "first register a project with ckpt projects add <path>",
            )
        })?;
    Ok(checkpoint_format::sha256_hex(&bytes))
}

/// Scheduled work must never fall back to the current directory.
pub(crate) fn registered_roots() -> Result<Vec<Root>, CliError> {
    Ok(registered(read()?))
}

/// Explicit paths bypass the catalog entirely. Unavailable projects stay
/// in a multi-project report, and one unmounted drive cannot hide another.
pub(crate) fn roots(paths: &[String]) -> Result<Vec<Root>, CliError> {
    let here = [String::from(".")];
    let paths = if paths.is_empty() {
        let entries = read()?;
        if !entries.is_empty() {
            return Ok(registered(entries));
        }
        &here
    } else {
        paths
    };
    let mut seen = BTreeSet::new();
    Ok(paths
        .iter()
        .filter_map(|path| match Entry::locate(path) {
            Ok(e) if seen.insert(e.identity.clone()) => {
                let project = e.project();
                Some((e.path, Ok(project)))
            }
            Ok(_) => None,
            Err(why) => Some((path.clone(), Err(why))),
        })
        .collect())
}

/// Idempotent enrollment for the same checkout the caller is about to use.
pub(crate) fn register_checkout(path: &str) -> Result<bool, CliError> {
    Ok(!edit(true, &[path.to_owned()])?.is_empty())
}

/// Lock the directory because every save replaces the file.
/// Resolve Git paths before taking the lock. A stale entry can always
/// be removed by its last known absolute path, even on a missing drive.
fn edit(add: bool, paths: &[String]) -> Result<Vec<Root>, CliError> {
    let mut requested = Vec::new();
    for path in paths {
        let named = lexical_resolve(Path::new(path));
        let entry = match Entry::locate(path) {
            Ok(entry) => Some(entry),
            Err(why) if add => return Err(fail("projects/no-project", why)),
            Err(_) => None,
        };
        requested.push((named, entry));
    }
    let dir = state_dir().ok_or_else(|| {
        fail(
            "projects/no-state-dir",
            "set XDG_STATE_HOME or HOME to an absolute path",
        )
    })?;
    if !add && !dir.try_exists()? {
        return Ok(Vec::new());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let root = open(&dir)?;
    // waits: the project catalog and its directory lock are Linux-only.
    let lock = File::open(&dir)?;
    lock.lock()?;
    root.assert_path_binding(&dir)?;
    let mut entries = load(&root)?;
    let mut changed = Vec::new();
    for (named, located) in requested {
        // Exact names win. A project with a missing .git may now
        // resolve as a subdirectory of another registered project.
        let found = entries
            .iter()
            .position(|e| same_path(Path::new(&e.path), &named))
            .or_else(|| {
                located.as_ref().and_then(|wanted| {
                    entries
                        .iter()
                        // real-path: match the exact catalog spelling or the directory identity.
                        .position(|e| e.path == wanted.path || e.identity == wanted.identity)
                })
            });
        if add {
            let wanted = located.expect("only remove accepts a missing repository");
            if let Some(i) = found {
                if entries[i] != wanted {
                    let old = &entries[i].path;
                    return Err(fail("projects/changed", format!("inspect and remove the old registration {old:?} before adding this repository")));
                }
            } else {
                changed.push((wanted.path.clone(), Ok(wanted.project())));
                entries.push(wanted);
            }
        } else if let Some(i) = found {
            let old = entries.remove(i);
            let project = old.project();
            changed.push((old.path, Ok(project)));
        }
    }
    if !changed.is_empty() {
        save(&root, &entries)?;
    }
    Ok(changed)
}

pub(crate) fn cmd_projects(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let (action, paths) = parsed
        .positional
        .split_first()
        .map_or(("list", &[][..]), |(word, rest)| (word.as_str(), rest));
    let paths = [paths, &parsed.rest].concat();
    let entries = match action {
        "list" if paths.is_empty() => registered_roots()?,
        "add" | "remove" if !paths.is_empty() && !paths.iter().any(String::is_empty) => {
            edit(action == "add", &paths)?
        }
        _ => return Err(fail(
            "cli/usage",
            "use ckpt projects list, ckpt projects add <path>... or ckpt projects remove <path>...",
        )),
    };
    let changed = if action == "list" { 0 } else { entries.len() };
    let unit = if entries.len() == 1 {
        "project"
    } else {
        "projects"
    };
    let mut lines = vec![match action {
        "add" if changed == 0 => {
            "Already registered. Run `ckpt cleanup` to inspect worktrees.".into()
        }
        "add" => format!("Registered {changed} {unit}. Run `ckpt cleanup` to inspect worktrees."),
        "remove" if changed == 0 => "No matching registrations.".into(),
        "remove" => format!("Forgot {changed} {unit}. All files and saves remain in place."),
        _ if entries.is_empty() => {
            "No projects registered. Run `ckpt projects add <path>` to remember one.".into()
        }
        _ => format!("{} registered {unit}", entries.len()),
    }];
    let mut incomplete = false;
    let mut rows = Vec::new();
    for (path, result) in entries {
        let error = match result {
            Ok(_) => {
                lines.push(format!("  {path:?}"));
                JsonValue::Null
            }
            Err(why) => {
                incomplete = true;
                lines.push(format!("  {path:?}  {why:?}"));
                JsonValue::from(why)
            }
        };
        let common = Path::new(&path).join(".git");
        rows.push(JsonValue::from(JsonObject::from([
            ("path", JsonValue::from(path)),
            ("common", JsonValue::from(common.to_string_lossy().as_ref())),
            ("error", error),
        ])));
    }
    let doc = JsonObject::from([
        ("schema", SCHEMA.into()),
        ("action", action.into()),
        ("changed", JsonValue::Int(changed as i64)),
        ("projects", JsonValue::Array(rows)),
    ]);
    emit(parsed, &doc.into(), &lines, stdout)?;
    Ok(if incomplete { 3 } else { 0 })
}
