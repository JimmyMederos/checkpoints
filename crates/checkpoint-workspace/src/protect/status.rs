//! What the last run saw (`workspaces/protect.json`), and what of it still
//! counts.

use super::*;

const SCHEMA: i64 = 1;
const FILE: &str = "protect.json";

/// What is known of one worktree's files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    /// Saved, and nothing changed until the last look.
    Protected,
    NotProtected,
    /// Another command of ckpt's has it: it was released, say.
    LeftAlone,
}

impl RowState {
    pub fn word(self) -> &'static str {
        match self {
            RowState::Protected => "protected",
            RowState::NotProtected => "not_protected",
            RowState::LeftAlone => "left_alone",
        }
    }
}

/// One worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// As Git says it.
    pub path: String,
    pub state: RowState,
    /// Why it is not protected, or left alone.
    pub reason: Option<String>,
    pub name: Option<String>,
    pub workspace_id: Option<String>,
    /// When the run looked at it.
    pub checked_at: String,
    /// The last save, and when it was seen to hold what is in the worktree.
    pub checkpoint: Option<String>,
    pub saved_at: Option<String>,
    /// What that save says it has not.
    pub left_out: Vec<String>,
    /// The commit of a detached HEAD, and whether a ref leads to it (`None`: Git
    /// did not say).
    pub detached_at: Option<String>,
    pub held: Option<bool>,
    /// Of the look before that save. `None`: not one to rely on.
    pub(super) digest: Option<String>,
}

impl Row {
    pub(super) fn new(path: &str, checked_at: String) -> Row {
        Row {
            path: path.to_owned(),
            state: RowState::NotProtected,
            reason: None,
            name: None,
            workspace_id: None,
            checked_at,
            checkpoint: None,
            saved_at: None,
            left_out: Vec::new(),
            detached_at: None,
            held: None,
            digest: None,
        }
    }

    pub(super) fn refused(mut self, why: &str) -> Row {
        self.state = RowState::NotProtected;
        self.reason = Some(why.to_owned());
        self
    }

    pub(super) fn left_alone(mut self, why: &str) -> Row {
        self.state = RowState::LeftAlone;
        self.reason = Some(why.to_owned());
        self
    }

    pub(super) fn failed(self, tree: &Path, err: &CheckpointError) -> Row {
        if staging::gone(tree) {
            return self.refused("it went away while ckpt looked at it");
        }
        self.refused(&format!("{} [{}]", err.message, err.code))
    }

    /// The worktree is the workspace `record`; `old` is what the last run said.
    pub(super) fn is_of(&mut self, registry: &Registry, record: &Record, old: Option<&Row>) {
        self.name = Some(record.name.clone());
        self.workspace_id = Some(record.workspace_id.clone());
        let last = last_save(registry, record);
        self.checkpoint = last.as_ref().map(|(id, _)| id.clone());
        self.saved_at = last.map(|(_, at)| at);
        let same = |old: &&Row| {
            old.workspace_id == self.workspace_id
                && old.checkpoint == self.checkpoint
                && old.checkpoint.is_some()
        };
        if let Some(old) = old.filter(same) {
            self.saved_at = old.saved_at.clone();
            self.digest = old.digest.clone();
            self.left_out = old.left_out.clone();
        }
    }

    pub fn to_json(&self) -> JsonObject {
        let text =
            |value: &Option<String>| value.as_deref().map_or(JsonValue::Null, JsonValue::from);
        JsonObject::from([
            ("path", JsonValue::from(self.path.as_str())),
            ("state", JsonValue::from(self.state.word())),
            ("reason", text(&self.reason)),
            ("name", text(&self.name)),
            ("workspace_id", text(&self.workspace_id)),
            ("checked_at", JsonValue::from(self.checked_at.as_str())),
            ("checkpoint", text(&self.checkpoint)),
            ("saved_at", text(&self.saved_at)),
            (
                "left_out",
                JsonValue::Array(
                    self.left_out
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            ),
            ("detached_at", text(&self.detached_at)),
            (
                "commit_held",
                self.held.map_or(JsonValue::Null, JsonValue::Bool),
            ),
        ])
    }

    fn from_json(value: &JsonValue) -> Option<Row> {
        let o = value.as_object()?;
        let text = |key: &str| o.get(key).and_then(JsonValue::as_str).map(str::to_owned);
        let state = text("state")?;
        let states = [
            RowState::Protected,
            RowState::NotProtected,
            RowState::LeftAlone,
        ];
        Some(Row {
            path: text("path")?,
            state: states.into_iter().find(|one| one.word() == state)?,
            reason: text("reason"),
            name: text("name"),
            workspace_id: text("workspace_id"),
            checked_at: text("checked_at")?,
            checkpoint: text("checkpoint"),
            saved_at: text("saved_at"),
            left_out: {
                let all = o.get("left_out")?.as_array()?.iter();
                all.map(|s| s.as_str().map(str::to_owned))
                    .collect::<Option<_>>()?
            },
            // Asked of Git each time.
            detached_at: None,
            held: None,
            digest: text("digest"),
        })
    }
}

/// The file that a run writes when it is done.
#[derive(Debug, Clone, Default)]
pub struct Status {
    /// When the last run over all worktrees began.
    pub last_run_at: Option<String>,
    pub(super) rules: Option<String>,
    pub rows: Vec<Row>,
}

impl Status {
    /// `Err`: why nothing is known.
    pub(super) fn read(registry: &Registry) -> Result<Status, String> {
        let read = PlatformRootedDir::open(registry.store())
            .and_then(|store| store.read_file_bounded(&format!("{REGISTRY_DIR}/{FILE}"), BUDGET));
        let Some(bytes) = read.map_err(|err| err.message)? else {
            return Err("no `ckpt protect` has finished yet".to_string());
        };
        let value = parse_json_bytes(&bytes).map_err(|err| err.message)?;
        let parsed = || {
            let o = value.as_object()?;
            let text = |key: &str| o.get(key).and_then(JsonValue::as_str).map(str::to_owned);
            (o.get("schema")?.as_int()? == SCHEMA).then_some(())?;
            let rows = o.get("worktrees")?.as_array()?.iter().map(Row::from_json);
            Some(Status {
                last_run_at: text("last_run_at"),
                rules: text("rules"),
                rows: rows.collect::<Option<_>>()?,
            })
        };
        parsed().ok_or_else(|| "it is not one that this ckpt can read".to_string())
    }

    pub(super) fn write(&self, registry: &Registry) -> Result<(), CheckpointError> {
        let text =
            |value: &Option<String>| value.as_deref().map_or(JsonValue::Null, JsonValue::from);
        let rows = self.rows.iter().map(|row| {
            let mut row_json = row.to_json();
            row_json.set("digest", text(&row.digest));
            JsonValue::Object(row_json)
        });
        let doc = JsonValue::Object(JsonObject::from([
            ("schema", JsonValue::Int(SCHEMA)),
            ("last_run_at", text(&self.last_run_at)),
            ("rules", text(&self.rules)),
            ("worktrees", JsonValue::Array(rows.collect())),
        ]));
        let store = PlatformRootedDir::open(registry.store())?;
        let bytes = canonical_bytes(&doc)?;
        let rel = format!("{REGISTRY_DIR}/{FILE}");
        store
            .durable_write(&rel, &bytes, PublishOptions::DURABLE)
            .map(drop)
    }

    pub(super) fn row(&self, path: &str) -> Option<&Row> {
        self.rows.iter().find(|row| row.path == path) // real-path: as Git wrote both
    }

    /// What can be said now of every worktree that Git has: what the last run
    /// saw, where that still counts. Saves and changes nothing.
    pub fn now(registry: &Registry, project: &Project) -> Result<Status, CheckpointError> {
        let now = SystemTime::now();
        let listed = worktrees(project)?;
        let read = Status::read(registry);
        let unseen = match &read {
            Ok(_) => "no run has looked at it yet".to_string(),
            Err(why) => format!("what the last run saw is not known: {why}"),
        };
        let mut status = read.unwrap_or_default();
        let records = registry.list()?.records;
        let mut rows: Vec<Row> = Vec::new();
        for at in &listed {
            let Some(row) = status.row(&at.shown).cloned() else {
                rows.push(Row::new(&at.shown, iso(now)).refused(&unseen));
                continue;
            };
            rows.push(row.still(at, &records, now));
        }
        for record in records
            .iter()
            .filter(|record| unlisted(project, record, &listed))
        {
            let mut row = Row::new(&record.path, iso(now));
            row.is_of(registry, record, None);
            rows.push(row.refused("Git no longer has it here: it was removed or moved since"));
        }
        look_at_detached(project, &listed, &mut rows);
        status.rows = rows;
        Ok(status)
    }
}

impl Row {
    /// What the last run saw, unless that is not so any more or too long ago.
    fn still(self, at: &Listed, records: &[Record], now: SystemTime) -> Row {
        let Some(tree) = at
            .path
            .as_deref()
            .filter(|_| self.state != RowState::NotProtected)
        else {
            return self;
        };
        if self.state == RowState::LeftAlone {
            let is_it = |r: &&Record| self.workspace_id.as_ref() == Some(&r.workspace_id);
            let still = records.iter().find(is_it).is_some_and(|r| {
                r.state != STATE_READY || (r.released_at.is_some() && liveness(r).is_ok())
            });
            return if still {
                self
            } else {
                self.refused("it changed since the last run")
            };
        }
        if staging::gone(tree) {
            return self.refused(&not_there(at));
        }
        let id = linked(tree).ok().flatten().and_then(|git| git.id);
        if id != self.workspace_id {
            return self.refused("another worktree was made here since the last run");
        }
        let checked = parse_iso_ms_utc(&self.checked_at);
        let ago = checked.and_then(|at| u64::try_from(ms(now) - at).ok());
        match ago.map(Duration::from_millis) {
            Some(ago) if ago <= FRESH => self,
            Some(ago) => self.refused(&format!(
                "ckpt last looked at it {} ago, and does not know what changed since",
                crate::activity::age(ago)
            )),
            None => self.refused("the last look at it is dated later than now"),
        }
    }
}
