//! The workspace registry: which working trees exist, under what identity.
//!
//! One JSON document per workspace under the store's `workspaces/` directory
//! (`.checkpoints/workspaces/<workspace_id>.json`), plus a marker file
//! [`MARKER_FILE`] in the root of each registered tree. The registry answers
//! "what working trees does this store know about"; the marker answers "is
//! the tree standing at this path the one the registry means". A later
//! reclaim deletes only when the record, the marker and the live directory
//! agree (WORKSPACES-V1 section 6), so every operation here is built to make
//! disagreement visible rather than to hide it.
//!
//! # Guarantees
//!
//! - Registering never moves or deletes anything, and writes exactly one
//!   file into the tree (the marker) plus, for a git tree, one line in the
//!   repository's local `info/exclude` so git does not offer the marker for
//!   commit.
//! - Every write is atomic and durable (stage beside the destination, fsync,
//!   rename, fsync the directory) through the store's rooted authority, and
//!   every mutation runs under the store lock with a bounded wait, so
//!   concurrent adopters serialize instead of failing.
//! - Reads take no lock and never write. A record that cannot be read is
//!   reported as damaged, never dropped.
//! - Paths are stored canonicalized (symlinks resolved), so the same tree
//!   reached through different links is one workspace.
//!
//! # Record (schema 1)
//!
//! ```text
//! { "schema": 1, "workspace_id": "ws-<16 hex>", "name": "<unique name>",
//!   "path": "<canonical absolute path>", "project_id": "<id>" | null,
//!   "base": { "checkpoint": "<id>" | null, "vcs_rev": "<rev>" | null },
//!   "policy_hash": "<sha256 of .ckptignore>" | null,
//!   "backend": "adopted", "state": "ready",
//!   "created_at": "<iso>", "last_seen_at": "<iso>",
//!   "rescue_head": "<head>"?, "marker_nonce": "<32 hex>" }
//! ```
//!
//! # Marker (schema 1)
//!
//! ```text
//! { "schema": 1, "workspace_id": "...", "marker_nonce": "...", "store": "<store dir>" }
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::{
    canonical_bytes, parse_json_bytes, sha256_hex, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};
use checkpoint_store::{iso_ms_utc, random_bytes_from, with_lock, GetrandomSource};

/// Registry directory inside the store.
pub const REGISTRY_DIR: &str = "workspaces";
/// The in-tree marker file.
pub const MARKER_FILE: &str = ".checkpoint-workspace";
pub const REGISTRY_SCHEMA: i64 = 1;
/// The backend recorded for a tree that was registered rather than created.
pub const BACKEND_ADOPTED: &str = "adopted";
pub const STATE_READY: &str = "ready";

const RECORD_BUDGET: ByteBudget = ByteBudget {
    role: "workspace-record",
    bytes: 256 * 1024,
};
const MARKER_BUDGET: ByteBudget = ByteBudget {
    role: "workspace-marker",
    bytes: 16 * 1024,
};
const POLICY_BUDGET: ByteBudget = ByteBudget {
    role: "workspace-policy",
    bytes: 4 * 1024 * 1024,
};
/// How long a mutation waits for another process's hold of the store lock.
const LOCK_WAIT: Duration = Duration::from_secs(15);
const LOCK_BACKOFF: Duration = Duration::from_millis(15);
const MAX_NAME_BYTES: usize = 128;

/// One registered workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub workspace_id: String,
    pub name: String,
    /// Canonical absolute path, as UTF-8.
    pub path: String,
    pub project_id: Option<String>,
    pub base_checkpoint: Option<String>,
    pub base_vcs_rev: Option<String>,
    pub policy_hash: Option<String>,
    pub backend: String,
    pub state: String,
    pub created_at: String,
    pub last_seen_at: String,
    pub rescue_head: Option<String>,
    pub marker_nonce: String,
}

fn opt(value: &Option<String>) -> JsonValue {
    value.as_deref().map_or(JsonValue::Null, JsonValue::from)
}

impl Record {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("schema", JsonValue::Int(REGISTRY_SCHEMA));
        o.set("workspace_id", JsonValue::from(self.workspace_id.as_str()));
        o.set("name", JsonValue::from(self.name.as_str()));
        o.set("path", JsonValue::from(self.path.as_str()));
        o.set("project_id", opt(&self.project_id));
        o.set(
            "base",
            JsonValue::Object(JsonObject::from([
                ("checkpoint", opt(&self.base_checkpoint)),
                ("vcs_rev", opt(&self.base_vcs_rev)),
            ])),
        );
        o.set("policy_hash", opt(&self.policy_hash));
        o.set("backend", JsonValue::from(self.backend.as_str()));
        o.set("state", JsonValue::from(self.state.as_str()));
        o.set("created_at", JsonValue::from(self.created_at.as_str()));
        o.set("last_seen_at", JsonValue::from(self.last_seen_at.as_str()));
        if self.rescue_head.is_some() {
            o.set("rescue_head", opt(&self.rescue_head));
        }
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        JsonValue::Object(o)
    }

    /// Strict decode: wrong shape is an error string, not a guess.
    pub fn from_json(value: &JsonValue) -> Result<Record, String> {
        let o = value.as_object().ok_or("not a JSON object")?;
        let schema = o.get("schema").and_then(JsonValue::as_int);
        if schema != Some(REGISTRY_SCHEMA) {
            return Err(format!("unsupported schema {schema:?}"));
        }
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        let base = o.get("base").and_then(JsonValue::as_object);
        let base_field = |key: &str| {
            base.and_then(|b| b.get(key))
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        };
        Ok(Record {
            workspace_id: req("workspace_id")?,
            name: req("name")?,
            path: req("path")?,
            project_id: maybe("project_id"),
            base_checkpoint: base_field("checkpoint"),
            base_vcs_rev: base_field("vcs_rev"),
            policy_hash: maybe("policy_hash"),
            backend: req("backend")?,
            state: req("state")?,
            created_at: req("created_at")?,
            last_seen_at: req("last_seen_at")?,
            rescue_head: maybe("rescue_head"),
            marker_nonce: req("marker_nonce")?,
        })
    }
}

/// A registry file that could not be read as a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damaged {
    pub file: String,
    pub reason: String,
}

/// Everything the registry holds, with what could not be read named.
#[derive(Debug, Clone, Default)]
pub struct Listing {
    /// Oldest first (creation time, then id).
    pub records: Vec<Record>,
    pub damaged: Vec<Damaged>,
}

/// What is at the registered path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathState {
    Ok,
    Missing,
    NotDirectory,
    Unreadable(String),
}

/// Whether the in-tree marker agrees with the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerState {
    Ok,
    Missing,
    /// A marker is there but names another workspace or another nonce.
    Mismatch,
    Unreadable(String),
    /// The path itself is not usable, so the marker was not looked for.
    NotChecked,
}

/// The cheap liveness check `ws list` makes: two stats and one small read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Liveness {
    pub path: PathState,
    pub marker: MarkerState,
}

impl Liveness {
    pub fn is_ok(&self) -> bool {
        self.path == PathState::Ok && self.marker == MarkerState::Ok
    }
}

/// The marker as read from a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub workspace_id: String,
    pub marker_nonce: String,
}

impl Marker {
    fn to_bytes(&self, store: &Path) -> Result<Vec<u8>, CheckpointError> {
        let mut bytes = canonical_bytes(&JsonValue::Object(JsonObject::from([
            ("schema", JsonValue::Int(REGISTRY_SCHEMA)),
            ("workspace_id", JsonValue::from(self.workspace_id.as_str())),
            ("marker_nonce", JsonValue::from(self.marker_nonce.as_str())),
            ("store", JsonValue::from(store.to_string_lossy().as_ref())),
        ])))?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    fn parse(bytes: &[u8]) -> Option<Marker> {
        let value = parse_json_bytes(bytes).ok()?;
        let o = value.as_object()?;
        Some(Marker {
            workspace_id: o.get("workspace_id")?.as_str()?.to_owned(),
            marker_nonce: o.get("marker_nonce")?.as_str()?.to_owned(),
        })
    }
}

/// What `adopt` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptKind {
    /// A new record and marker.
    Registered,
    /// The tree was already registered and its marker agreed: nothing written.
    AlreadyRegistered,
    /// Registered, but the marker was missing or stale: rewritten from the record.
    MarkerRepaired,
    /// The marker named a workspace whose old path is gone: the record now
    /// points here.
    Moved { from: String },
    /// The marker named a workspace that still exists elsewhere (a copied
    /// tree): this tree got a new identity.
    Copied { of: String },
}

#[derive(Debug, Clone)]
pub struct AdoptOutcome {
    pub record: Record,
    pub kind: AdoptKind,
    /// `Some(true)`: the marker is excluded from git via the repository's
    /// local exclude file. `Some(false)`: this is a git tree and that failed.
    /// `None`: not a git tree.
    pub git_excluded: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
pub struct AdoptRequest<'a> {
    pub tree: &'a Path,
    /// An explicit name; refused when taken. Without one the directory's
    /// name is used, numbered when taken.
    pub name: Option<&'a str>,
    pub project_id: Option<&'a str>,
}

/// The registry of one store.
#[derive(Debug, Clone)]
pub struct Registry {
    store: PathBuf,
}

fn detail(pairs: impl IntoIterator<Item = (&'static str, JsonValue)>) -> JsonObject {
    let mut o = JsonObject::new();
    for (k, v) in pairs {
        o.set(k, v);
    }
    o
}

fn now_iso() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    iso_ms_utc(ms)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_record_file(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".json")?;
    let digits = stem.strip_prefix("ws-")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit())).then_some(stem)
}

/// Canonical absolute path of an existing tree (symlinks resolved).
pub fn canonical_tree(path: &Path) -> Result<PathBuf, CheckpointError> {
    let canonical = std::fs::canonicalize(path).map_err(|err| {
        refusal(
            if err.kind() == std::io::ErrorKind::NotFound {
                "ws/no-such-path"
            } else {
                "ws/path-unreadable"
            },
            format!("cannot resolve {}: {err}", path.display()),
            detail([("path", JsonValue::from(path.display().to_string()))]),
        )
    })?;
    Ok(strip_verbatim(canonical))
}

/// Windows `canonicalize` returns `\\?\C:\...`; keep the plain form so paths
/// compare and print like the ones users type.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

fn validate_name(name: &str) -> Result<(), CheckpointError> {
    let bad = name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.chars().any(|c| c.is_control() || c == '/' || c == '\\');
    if bad {
        return Err(refusal(
            "ws/bad-name",
            "a workspace name is 1-128 characters with no slashes or control characters",
            detail([("name", JsonValue::from(name))]),
        ));
    }
    Ok(())
}

fn derived_name(tree: &Path) -> String {
    let base = tree
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .take(MAX_NAME_BYTES - 8)
        .collect();
    if cleaned.is_empty() {
        "workspace".to_string()
    } else {
        cleaned
    }
}

impl Registry {
    pub fn open(store: impl Into<PathBuf>) -> Registry {
        Registry {
            store: store.into(),
        }
    }

    pub fn store(&self) -> &Path {
        &self.store
    }

    fn rel(id: &str) -> String {
        format!("{REGISTRY_DIR}/{id}.json")
    }

    /// Every record, without taking the lock. A store with no registry is an
    /// empty listing; a file that cannot be read is listed as damaged.
    pub fn list(&self) -> Result<Listing, CheckpointError> {
        let mut listing = Listing::default();
        if std::fs::symlink_metadata(&self.store).is_err() {
            return Ok(listing);
        }
        let authority = PlatformRootedDir::open(&self.store)?;
        let Some(entries) = authority.read_dir(REGISTRY_DIR)? else {
            return Ok(listing);
        };
        let mut names: Vec<String> = entries
            .iter()
            .filter_map(|e| e.name.to_str().map(str::to_owned))
            .collect();
        names.sort();
        for name in names {
            let Some(stem) = is_record_file(&name) else {
                continue;
            };
            let rel = format!("{REGISTRY_DIR}/{name}");
            let outcome = match authority.read_file_bounded(&rel, RECORD_BUDGET) {
                Ok(Some(bytes)) => parse_json_bytes(&bytes)
                    .map_err(|e| e.message)
                    .and_then(|v| Record::from_json(&v))
                    .and_then(|r| {
                        if r.workspace_id == stem {
                            Ok(r)
                        } else {
                            Err(format!(
                                "file is named {stem} but the record says {}",
                                r.workspace_id
                            ))
                        }
                    }),
                // Vanished between listing and reading (a concurrent reclaim).
                Ok(None) => continue,
                Err(err) => Err(err.message),
            };
            match outcome {
                Ok(record) => listing.records.push(record),
                Err(reason) => listing.damaged.push(Damaged { file: rel, reason }),
            }
        }
        listing.records.sort_by(|a, b| {
            (&a.created_at, &a.workspace_id).cmp(&(&b.created_at, &b.workspace_id))
        });
        Ok(listing)
    }

    fn write_record(
        &self,
        authority: &PlatformRootedDir,
        record: &Record,
    ) -> Result<(), CheckpointError> {
        let mut bytes = canonical_bytes(&record.to_json())?;
        bytes.push(b'\n');
        authority.durable_write(
            &Self::rel(&record.workspace_id),
            &bytes,
            PublishOptions::DURABLE,
        )?;
        Ok(())
    }

    /// Run `f` under the store lock, waiting for other holders.
    fn locked<T>(
        &self,
        command: &str,
        mut f: impl FnMut() -> Result<T, CheckpointError>,
    ) -> Result<T, CheckpointError> {
        let started = Instant::now();
        loop {
            match with_lock(&self.store, command, |_| f()) {
                Err(err)
                    if matches!(err.code, "lock/held" | "lock/contended")
                        && started.elapsed() < LOCK_WAIT =>
                {
                    std::thread::sleep(LOCK_BACKOFF);
                }
                other => return other,
            }
        }
    }

    /// Register an existing working tree. See the module docs for what it
    /// writes; it never moves, renames or deletes anything.
    pub fn adopt(&self, request: AdoptRequest<'_>) -> Result<AdoptOutcome, CheckpointError> {
        if let Some(name) = request.name {
            validate_name(name)?;
        }
        let tree = canonical_tree(request.tree)?;
        let tree_text = tree
            .to_str()
            .ok_or_else(|| {
                refusal(
                    "ws/path-not-utf8",
                    "the registry stores paths as UTF-8 text; this path is not",
                    detail([("path", JsonValue::from(tree.to_string_lossy().as_ref()))]),
                )
            })?
            .to_owned();
        let meta = std::fs::metadata(&tree).map_err(|e| {
            refusal(
                "ws/path-unreadable",
                format!("cannot inspect {tree_text}: {e}"),
                detail([("path", JsonValue::from(tree_text.as_str()))]),
            )
        })?;
        if !meta.is_dir() {
            return Err(refusal(
                "ws/not-a-directory",
                format!("{tree_text} is not a directory"),
                detail([("path", JsonValue::from(tree_text.as_str()))]),
            ));
        }
        let store_real = std::fs::canonicalize(&self.store)
            .map(strip_verbatim)
            .unwrap_or_else(|_| self.store.clone());
        if tree.starts_with(&store_real) {
            return Err(refusal(
                "ws/inside-store",
                "a store's own directory cannot be registered as a workspace",
                detail([
                    ("path", JsonValue::from(tree_text.as_str())),
                    (
                        "store",
                        JsonValue::from(store_real.to_string_lossy().as_ref()),
                    ),
                ]),
            ));
        }

        let outcome = self.locked("ws-adopt", || {
            self.adopt_locked(&request, &tree, &tree_text, &store_real)
        })?;
        let git_excluded = exclude_marker_from_git(&tree);
        Ok(AdoptOutcome {
            git_excluded,
            ..outcome
        })
    }

    fn adopt_locked(
        &self,
        request: &AdoptRequest<'_>,
        tree: &Path,
        tree_text: &str,
        store_real: &Path,
    ) -> Result<AdoptOutcome, CheckpointError> {
        let listing = self.list()?;
        let authority = PlatformRootedDir::open(&self.store)?;
        let tree_dir = PlatformRootedDir::open(tree)?;
        let marker = read_marker(&tree_dir)?;
        let outcome = |record: Record, kind: AdoptKind| AdoptOutcome {
            record,
            kind,
            git_excluded: None,
        };

        // 1. Already registered at this path.
        if let Some(existing) = listing.records.iter().find(|r| r.path == tree_text) {
            let agrees = matches!(&marker, MarkerRead::Valid(m)
                if m.workspace_id == existing.workspace_id
                    && m.marker_nonce == existing.marker_nonce);
            if agrees {
                return Ok(outcome(existing.clone(), AdoptKind::AlreadyRegistered));
            }
            let bytes = Marker {
                workspace_id: existing.workspace_id.clone(),
                marker_nonce: existing.marker_nonce.clone(),
            }
            .to_bytes(store_real)?;
            tree_dir.durable_write(MARKER_FILE, &bytes, PublishOptions::DURABLE)?;
            let mut touched = existing.clone();
            touched.last_seen_at = now_iso();
            self.write_record(&authority, &touched)?;
            return Ok(outcome(touched, AdoptKind::MarkerRepaired));
        }

        // 2. The marker names a registered workspace that lives elsewhere.
        let mut kind = AdoptKind::Registered;
        if let MarkerRead::Valid(m) = &marker {
            if let Some(old) = listing
                .records
                .iter()
                .find(|r| r.workspace_id == m.workspace_id && r.marker_nonce == m.marker_nonce)
            {
                if liveness(old).is_ok() {
                    // The original still stands: this tree is a copy of it
                    // and gets a fresh identity.
                    kind = AdoptKind::Copied {
                        of: old.workspace_id.clone(),
                    };
                } else {
                    let from = old.path.clone();
                    let mut moved = old.clone();
                    moved.path = tree_text.to_owned();
                    moved.last_seen_at = now_iso();
                    self.write_record(&authority, &moved)?;
                    return Ok(outcome(moved, AdoptKind::Moved { from }));
                }
            }
        }

        // 3. New identity.
        self.register_new(
            request,
            &listing,
            &authority,
            &tree_dir,
            tree_text,
            store_real,
            kind,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn register_new(
        &self,
        request: &AdoptRequest<'_>,
        listing: &Listing,
        authority: &PlatformRootedDir,
        tree_dir: &PlatformRootedDir,
        tree_text: &str,
        store_real: &Path,
        kind: AdoptKind,
    ) -> Result<AdoptOutcome, CheckpointError> {
        let taken = |name: &str| listing.records.iter().any(|r| r.name == name);
        let name = match request.name {
            Some(name) if taken(name) => {
                return Err(refusal(
                    "ws/name-taken",
                    format!("a workspace named `{name}` is already registered"),
                    detail([("name", JsonValue::from(name))]),
                ));
            }
            Some(name) => name.to_owned(),
            None => {
                let base = derived_name(Path::new(tree_text));
                let mut candidate = base.clone();
                let mut n = 2;
                while taken(&candidate) {
                    candidate = format!("{base}-{n}");
                    n += 1;
                }
                candidate
            }
        };
        let id_bytes = random_bytes_from(&GetrandomSource, 8)?;
        let nonce_bytes = random_bytes_from(&GetrandomSource, 16)?;
        let now = now_iso();
        let policy_hash = match tree_dir.read_file_bounded(".ckptignore", POLICY_BUDGET) {
            Ok(Some(bytes)) => Some(sha256_hex(&bytes)),
            _ => None,
        };
        let record = Record {
            workspace_id: format!("ws-{}", hex(&id_bytes)),
            name,
            path: tree_text.to_owned(),
            project_id: request.project_id.map(str::to_owned),
            base_checkpoint: None,
            base_vcs_rev: None,
            policy_hash,
            backend: BACKEND_ADOPTED.to_string(),
            state: STATE_READY.to_string(),
            created_at: now.clone(),
            last_seen_at: now,
            rescue_head: None,
            marker_nonce: hex(&nonce_bytes),
        };
        // Marker first: a crash between the two leaves an unclaimed marker,
        // which a later adopt treats as foreign and replaces. The other
        // order would leave a record whose tree can never agree with it.
        let marker_bytes = Marker {
            workspace_id: record.workspace_id.clone(),
            marker_nonce: record.marker_nonce.clone(),
        }
        .to_bytes(store_real)?;
        tree_dir.durable_write(MARKER_FILE, &marker_bytes, PublishOptions::DURABLE)?;
        self.write_record(authority, &record)?;
        Ok(AdoptOutcome {
            record,
            kind,
            git_excluded: None,
        })
    }
}

enum MarkerRead {
    Absent,
    Valid(Marker),
    /// Present but not a marker we can read (replaced on adopt).
    Foreign,
}

/// A marker that is a link, a directory or too large is an error, never
/// followed and never overwritten.
fn read_marker(tree: &PlatformRootedDir) -> Result<MarkerRead, CheckpointError> {
    Ok(match tree.read_file_bounded(MARKER_FILE, MARKER_BUDGET)? {
        None => MarkerRead::Absent,
        Some(bytes) => Marker::parse(&bytes).map_or(MarkerRead::Foreign, MarkerRead::Valid),
    })
}

/// The cheap check `ws list` makes for one record.
pub fn liveness(record: &Record) -> Liveness {
    let path = Path::new(&record.path);
    let path_state = match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => PathState::Ok,
        Ok(_) => PathState::NotDirectory,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PathState::Missing,
        Err(e) => PathState::Unreadable(e.to_string()),
    };
    if path_state != PathState::Ok {
        return Liveness {
            path: path_state,
            marker: MarkerState::NotChecked,
        };
    }
    let marker = match PlatformRootedDir::open(path).and_then(|dir| read_marker(&dir)) {
        Ok(MarkerRead::Absent) => MarkerState::Missing,
        Ok(MarkerRead::Foreign) => MarkerState::Mismatch,
        Ok(MarkerRead::Valid(m)) => {
            if m.workspace_id == record.workspace_id && m.marker_nonce == record.marker_nonce {
                MarkerState::Ok
            } else {
                MarkerState::Mismatch
            }
        }
        Err(err) => MarkerState::Unreadable(err.message),
    };
    Liveness {
        path: path_state,
        marker,
    }
}

/// Keep the marker out of `git add -A`: append it to the repository's local
/// `info/exclude` (never to a tracked `.gitignore`). Best effort.
fn exclude_marker_from_git(tree: &Path) -> Option<bool> {
    std::fs::symlink_metadata(tree.join(".git")).ok()?;
    let attempt = || -> Option<()> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(tree)
            .args(["rev-parse", "--git-path", "info/exclude"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8(out.stdout).ok()?;
        let path = tree.join(text.trim());
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current.lines().any(|l| l.trim() == MARKER_FILE) {
            return Some(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()?;
        let lead = if current.is_empty() || current.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        file.write_all(format!("{lead}{MARKER_FILE}\n").as_bytes())
            .ok()
    };
    Some(attempt().is_some())
}

#[cfg(test)]
#[path = "registry/tests.rs"]
mod tests;
