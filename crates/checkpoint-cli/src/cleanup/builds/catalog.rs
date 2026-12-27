//! One atomic private record per account. Never store anything in a target,
//! its parent or the project. Lock the same directory as projects add/remove.
use super::*;
use checkpoint_format::{canonical_bytes, parse_json_bytes, sha256_hex};
use checkpoint_fs::{ByteBudget, PublishOptions};
use std::collections::BTreeSet;
use std::fs::File;

const FILE: &str = "builds.json";
const MAX: ByteBudget = ByteBudget::custom("build registrations", 2 << 20);

#[derive(Default)]
pub(super) struct Catalog {
    pub roots: Vec<Root>,
    pub claims: Vec<Claim>,
}

#[derive(PartialEq, Eq)]
pub(super) struct Root {
    pub path: String,
    pub identity: String,
    pub project: String,
    pub project_id: String,
}

#[derive(Clone)]
pub(super) struct Claim {
    pub path: String,
    pub identity: String,
    pub checkout: String,
    pub agent: String,
    pub id: String,
    pub started: String,
    pub released: Option<u64>,
}

pub(super) fn real(path: &str) -> Result<String, CliError> {
    let absolute = std::path::absolute(path)?;
    let resolved = real_path(&absolute)?;
    if resolved != absolute || !resolved.is_dir() {
        return Err(error(
            "builds/path",
            "use an existing directory without symlinks or .. components",
        ));
    }
    resolved
        .into_os_string()
        .into_string()
        .map_err(|_| error("builds/path", "use a UTF-8 directory"))
}

pub(super) fn identity(path: &str) -> Result<String, CliError> {
    projects::identity(Path::new(path)).map_err(|why| error("builds/changed", why))
}

impl Root {
    pub fn locate(project: &str, parent: &str) -> Result<Self, CliError> {
        let project = real(project)?;
        let repo = projects::registered_project(Path::new(&project))?;
        let path = real(parent)?;
        let dir = Path::new(&path);
        if dir.parent().is_none()
            || protect::repository(dir)?.is_some()
            || projects::state_dir().is_some_and(|p| dir.starts_with(p))
        {
            return Err(error(
                "builds/parent",
                "choose a dedicated parent outside Git and ckpt state",
            ));
        }
        let project_id = format!(
            "{}/{}",
            identity(&project)?,
            projects::identity(&repo.common).map_err(|why| error("builds/project", why))?
        );
        Ok(Self {
            identity: identity(&path)?,
            path,
            project,
            project_id,
        })
    }

    pub fn open(&self) -> Result<PlatformRootedDir, CliError> {
        let dir = PlatformRootedDir::open(Path::new(&self.path))?;
        if Self::locate(&self.project, &self.path)? != *self {
            return Err(error(
                "builds/changed",
                "registered project or build parent changed",
            ));
        }
        dir.assert_path_binding(Path::new(&self.path))?;
        Ok(dir)
    }

    fn value(&self) -> Value {
        JsonObject::from([
            ("path", self.path.as_str().into()),
            ("identity", self.identity.as_str().into()),
            ("project", self.project.as_str().into()),
            ("project_id", self.project_id.as_str().into()),
        ])
        .into()
    }
}

impl Claim {
    pub fn released_at(&self) -> Value {
        self.released.map_or(Value::Null, |ns| {
            stamp(UNIX_EPOCH + Duration::from_nanos(ns)).into()
        })
    }

    pub fn value(&self) -> Value {
        JsonObject::from([
            ("path", self.path.as_str().into()),
            ("identity", self.identity.as_str().into()),
            ("checkout", self.checkout.as_str().into()),
            ("agent", self.agent.as_str().into()),
            ("claim_id", self.id.as_str().into()),
            ("claimed_at", self.started.as_str().into()),
            ("released_at", self.released_at()),
            // Decimal text avoids rounding through JSON number implementations.
            (
                "released_ns",
                self.released
                    .map_or(Value::Null, |ns| ns.to_string().into()),
            ),
        ])
        .into()
    }
}

fn decode(bytes: &[u8]) -> Option<Catalog> {
    let mut doc = parse_json_bytes(bytes).ok()?.into_object()?;
    if doc.remove("checksum")?.as_str()? != sha256_hex(&canonical_bytes(&doc.clone().into()).ok()?)
        || doc.get("schema")?.as_int()? != 1
    {
        return None;
    }
    let mut state = Catalog::default();
    let mut paths = BTreeSet::new();
    let field = |o: &JsonObject, key: &str| {
        o.get(key)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    for row in doc.get("roots")?.as_array()? {
        let r = row.as_object()?;
        let path = field(r, "path")?;
        let project = field(r, "project")?;
        if !Path::new(&path).is_absolute()
            || !Path::new(&project).is_absolute()
            || !paths.insert(path.clone())
        {
            return None;
        }
        state.roots.push(Root {
            path,
            project,
            identity: field(r, "identity")?,
            project_id: field(r, "project_id")?,
        });
    }
    let mut ids = BTreeSet::new();
    for row in doc.get("claims")?.as_array()? {
        let c = row.as_object()?;
        let path = field(c, "path")?;
        let id = field(c, "claim_id")?;
        if !ids.insert(id.clone()) || !paths.insert(path.clone()) || state.parent(&path).is_none() {
            return None;
        }
        let released = match c.get("released_ns")? {
            Value::Null => None,
            v => Some(v.as_str()?.parse().ok()?),
        };
        state.claims.push(Claim {
            path,
            id,
            identity: field(c, "identity")?,
            agent: field(c, "agent")?,
            checkout: field(c, "checkout")?,
            started: field(c, "claimed_at")?,
            released,
        });
    }
    Some(state)
}

impl Catalog {
    pub fn parent(&self, path: &str) -> Option<&Root> {
        let parent = Path::new(path).parent()?;
        self.roots
            .iter()
            .find(|r| same_path(Path::new(&r.path), parent))
    }

    pub fn doc(&self) -> JsonObject {
        JsonObject::from([
            ("schema", 1.into()),
            (
                "roots",
                Value::Array(self.roots.iter().map(Root::value).collect()),
            ),
            (
                "claims",
                Value::Array(self.claims.iter().map(Claim::value).collect()),
            ),
        ])
    }

    pub fn key(&self) -> Result<String, CliError> {
        Ok(sha256_hex(&canonical_bytes(&self.doc().into())?))
    }

    pub fn load(root: &PlatformRootedDir) -> Result<Self, CliError> {
        match root.read_file_bounded(FILE, MAX)? {
            None => Ok(Self::default()),
            Some(bytes) => decode(&bytes).ok_or_else(|| {
                error(
                    "builds/invalid",
                    "builds.json is damaged or unsupported. No changes made",
                )
            }),
        }
    }

    pub fn read() -> Result<Self, CliError> {
        match projects::state_dir() {
            Some(dir) if dir.try_exists()? => Self::load(&projects::open(&dir)?),
            _ => Ok(Self::default()),
        }
    }

    pub fn edit<T>(change: impl FnOnce(&mut Self) -> Result<T, CliError>) -> Result<T, CliError> {
        let dir = projects::state_dir()
            .filter(|d| d.is_dir())
            .ok_or_else(|| {
                error(
                    "builds/no-project",
                    "register a project with ckpt projects add first",
                )
            })?;
        let root = projects::open(&dir)?;
        // waits: account directory locks are Linux-only.
        let lock = File::open(&dir)?;
        lock.lock()?;
        root.assert_path_binding(&dir)?;
        let mut state = Self::load(&root)?;
        let result = change(&mut state)?;
        let mut doc = state.doc();
        doc.set("checksum", state.key()?.into());
        let bytes = canonical_bytes(&doc.into())?;
        // A successful claim must always leave room for its own release.
        let reserve = state.claims.iter().filter(|c| c.released.is_none()).count() * 48;
        if (bytes.len() + reserve) as u64 > MAX.bytes {
            return Err(error("builds/full", "build registrations exceed 2 MiB"));
        }
        root.assert_path_binding(&dir)?;
        root.durable_write_with_mode(FILE, &bytes, 0o600, PublishOptions::DURABLE)?;
        Ok(result)
    }
}
