//! Coordination records live only in private account state. Lock the same
//! directory as projects add/remove. Managed targets contain only build output.
use super::*;
use checkpoint_format::{canonical_bytes, parse_json_bytes, sha256_hex};
use checkpoint_fs::{ByteBudget, PublishOptions};
use std::collections::BTreeSet;
use std::fs::File;

const FILE: &str = "builds.json";
const MAX: ByteBudget = ByteBudget::custom("build registrations", 2 << 20);

#[derive(Default)]
pub(in crate::cleanup) struct Catalog {
    generation: u64,
    pub sessions: Vec<agent::Session>,
    pub roots: Vec<Root>,
    pub claims: Vec<Claim>,
}

pub(in crate::cleanup) struct Root {
    pub path: String,
    pub identity: String,
    pub project: String,
    pub project_id: String,
    pub allocate: bool,
}

#[derive(Clone)]
pub(in crate::cleanup) struct Claim {
    pub path: String,
    pub identity: String,
    pub checkout: String,
    pub checkout_id: Option<String>,
    pub agent: String,
    pub id: String,
    pub started: String,
    pub released: Option<u64>,
    pub source: String,
    pub review_only: bool,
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
            allocate: false,
        })
    }

    // Allocation is a user preference, separate from the identities that
    // bind a registered parent to its project.
    pub fn same_location(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.project_id == other.project_id
            && same_path(Path::new(&self.path), Path::new(&other.path))
            && same_path(Path::new(&self.project), Path::new(&other.project))
    }

    pub fn open(&self) -> Result<PlatformRootedDir, CliError> {
        let dir = PlatformRootedDir::open(Path::new(&self.path))?;
        if !self.same_location(&Self::locate(&self.project, &self.path)?) {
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
            ("allocate", self.allocate.into()),
        ])
        .into()
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::cleanup) struct Owner {
    pub checkout: String,
    pub identity: Option<String>,
    pub legacy_project: Option<String>,
}

impl Owner {
    pub fn matches(&self, path: &Path) -> bool {
        same_path(Path::new(&self.checkout), path)
            || self
                .identity
                .as_deref()
                .is_some_and(|id| projects::identity(path).is_ok_and(|current| current == id))
    }
}

impl Claim {
    pub fn managed(&self) -> bool {
        matches!(self.source.as_str(), "allocated" | "reused")
    }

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
            ("checkout_id", view::text(&self.checkout_id)),
            ("agent", self.agent.as_str().into()),
            ("claim_id", self.id.as_str().into()),
            ("claimed_at", self.started.as_str().into()),
            ("target_source", self.source.as_str().into()),
            ("review_only", self.review_only.into()),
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
        || !matches!(
            (doc.get("schema")?.as_int()?, doc.get("sessions")),
            (1, None) | (2..=4, Some(_))
        )
    {
        return None;
    }
    let schema = doc.get("schema")?.as_int()?;
    let mut state = Catalog::default();
    let mut paths = BTreeSet::new();
    let field = |o: &JsonObject, key: &str| {
        o.get(key)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let mut defaults = BTreeSet::new();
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
        let allocate = schema == 4 && r.get("allocate")?.as_bool()?;
        if allocate && !defaults.insert(project.clone()) {
            return None;
        }
        state.roots.push(Root {
            allocate,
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
        let (source, review_only) = if schema >= 3 {
            let source = field(c, "target_source")?;
            let review = c.get("review_only")?.as_bool()?;
            match source.as_str() {
                "explicit" if !review => {}
                "CARGO_TARGET_DIR" | "CARGO_BUILD_TARGET_DIR" => {}
                "allocated" | "reused"
                    if schema == 4 && !review && field(c, "checkout_id").is_some() => {}
                _ => return None,
            }
            (source, review)
        } else {
            ("explicit".to_owned(), false)
        };
        state.claims.push(Claim {
            source,
            review_only,
            path,
            id,
            identity: field(c, "identity")?,
            agent: field(c, "agent")?,
            checkout: field(c, "checkout")?,
            checkout_id: match c.get("checkout_id") {
                None | Some(Value::Null) => None,
                _ => Some(field(c, "checkout_id")?),
            },
            started: field(c, "claimed_at")?,
            released,
        });
    }
    if schema >= 2 {
        state.sessions = agent::decode(&doc, &state.claims)?;
        state.generation = doc.get("generation")?.as_str()?.parse().ok()?;
        if state.generation == 0 {
            return None;
        }
    } else if doc.get("generation").is_some() {
        return None;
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

    fn record(&self) -> JsonObject {
        let mut doc = self.doc();
        // v1 writers must refuse, rather than silently drop, active sessions.
        if self.generation != 0 || !self.sessions.is_empty() {
            doc.set("generation", self.generation.to_string().into());
            // Older writers must not lose runner locks or turn historical
            // output into a handoff when editing an unrelated project.
            let guarded = self.sessions.iter().any(|s| s.runner)
                || self.claims.iter().any(|c| c.source != "explicit");
            let allocation = self.roots.iter().any(|r| r.allocate)
                || self.claims.iter().any(|c| c.managed())
                || self.sessions.iter().any(|s| s.managed());
            doc.set(
                "schema",
                if allocation {
                    4
                } else if guarded {
                    3
                } else {
                    2
                }
                .into(),
            );
            doc.set(
                "sessions",
                Value::Array(self.sessions.iter().map(|s| s.value()).collect()),
            );
        }
        doc
    }

    // A released output is still held if another active job owns its
    // checkout. A legacy claim lacks a directory identity, so a move could
    // place its checkout anywhere in the same repository.
    pub fn active_for(&self, claim: &Claim) -> bool {
        let shared = |path: &str, id: Option<&String>| {
            same_path(Path::new(path), Path::new(&claim.checkout))
                || id.is_some() && id == claim.checkout_id.as_ref()
        };
        self.sessions.iter().any(|s| {
            s.is_active()
                && (shared(&s.checkout, Some(&s.identity))
                    || s.target
                        .as_deref()
                        .is_some_and(|p| same_path(Path::new(p), Path::new(&claim.path))))
        }) || self.claims.iter().any(|c| {
            c.released.is_none()
                && (c.identity == claim.identity
                    || shared(&c.checkout, c.checkout_id.as_ref())
                    || c.checkout_id.is_none()
                        && self
                            .parent(&c.path)
                            .zip(self.parent(&claim.path))
                            .is_some_and(|(old, new)| {
                                same_path(Path::new(&old.project), Path::new(&new.project))
                            }))
        })
    }

    pub fn ownership(&self) -> Result<(Vec<Owner>, String), CliError> {
        if self.generation == 0 && self.sessions.is_empty() && self.claims.is_empty() {
            return Ok((Vec::new(), String::new()));
        }
        let mut record = self.record();
        record.remove("roots");
        let key = sha256_hex(&canonical_bytes(&record.into())?);
        let mut paths = BTreeSet::new();
        paths.extend(
            self.claims
                .iter()
                .filter(|c| c.released.is_none())
                .map(|c| Owner {
                    checkout: c.checkout.clone(),
                    identity: c.checkout_id.clone(),
                    legacy_project: if c.checkout_id.is_none() {
                        self.parent(&c.path).map(|root| root.project.clone())
                    } else {
                        None
                    },
                }),
        );
        paths.extend(
            self.sessions
                .iter()
                .filter(|s| s.is_active())
                .map(|s| Owner {
                    checkout: s.checkout.clone(),
                    identity: Some(s.identity.clone()),
                    legacy_project: None,
                }),
        );
        Ok((paths.into_iter().collect(), key))
    }

    pub fn key(&self) -> Result<String, CliError> {
        Ok(sha256_hex(&canonical_bytes(&self.record().into())?))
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
        let (root, _guard) = lock_account()?;
        let dir = projects::state_dir()
            .ok_or_else(|| error("builds/no-project", "state location changed"))?;
        let mut state = Self::load(&root)?;
        let old = state.ownership()?.1;
        let result = change(&mut state)?;
        // A start/release/remove cycle must never resurrect a preview ID.
        if old != state.ownership()?.1
            || (state.generation == 0 && state.roots.iter().any(|r| r.allocate))
        {
            state.generation = state
                .generation
                .checked_add(1)
                .ok_or_else(|| error("builds/full", "ownership generation exhausted"))?;
        }
        let mut doc = state.record();
        doc.set("checksum", state.key()?.into());
        let bytes = canonical_bytes(&doc.into())?;
        // A successful claim must always leave room for its own release.
        let reserve = state.claims.iter().filter(|c| c.released.is_none()).count() * 48
            + state.sessions.iter().filter(|s| s.is_active()).count() * 64;
        if (bytes.len() + reserve) as u64 > MAX.bytes {
            return Err(error("builds/full", "build registrations exceed 2 MiB"));
        }
        root.assert_path_binding(&dir)?;
        root.durable_write_with_mode(FILE, &bytes, 0o600, PublishOptions::DURABLE)?;
        Ok(result)
    }
}

pub(super) fn lock_account() -> Result<(PlatformRootedDir, File), CliError> {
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
    Ok((root, lock))
}
