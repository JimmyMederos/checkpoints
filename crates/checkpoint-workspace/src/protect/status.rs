//! What a look says of each worktree, and what the runs saw
//! (`workspaces/protect.json`).

use std::collections::{BTreeMap, HashSet};

use super::*;

const SCHEMA: i64 = 1;
const FILE: &str = "protect.json";

/// What is known of one worktree's files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    /// Saved, and nothing changed since, as far as the change times say.
    Protected,
    NotProtected,
    /// Another command of ckpt's is at work on it.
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

/// Read-back of this checkpoint during this invocation. Never saved in `Seen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    NotChecked,
    Verified(String),
    Failed,
}

impl Done {
    /// Check only the exact checkpoints that the look found up to date.
    /// Shared objects need reading only once per invocation.
    pub fn verify(&mut self, store: &Path) {
        let mut proven = HashSet::new();
        for row in &mut self.rows {
            if row.state != RowState::Protected {
                continue;
            }
            let result = row
                .checkpoint
                .as_ref()
                .ok_or_else(|| "no checkpoint found".to_string())
                .and_then(|id| {
                    crate::reclaim::verify_objects(store, id, &mut proven)
                        .map_err(|err| err.message)
                });
            row.verification = match result {
                Ok(_) => Verification::Verified(iso(SystemTime::now())),
                Err(why) => {
                    row.state = RowState::NotProtected;
                    row.reason = Some(format!(
                        "stored file verification failed: {why}. Run `ckpt verify`"
                    ));
                    Verification::Failed
                }
            };
        }
    }
}

/// One worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// As Git says it.
    pub path: String,
    pub state: RowState,
    pub verification: Verification,
    /// Why it is not protected, or left alone.
    pub reason: Option<String>,
    pub name: Option<String>,
    pub workspace_id: Option<String>,
    /// The last save, and when it was seen to hold what is in the worktree.
    pub checkpoint: Option<String>,
    pub saved_at: Option<String>,
    /// What that save says it has not.
    pub left_out: Vec<String>,
    /// The commit of a detached HEAD, and whether a ref leads to it (`None`: Git
    /// did not say).
    pub detached_at: Option<String>,
    pub held: Option<bool>,
}

fn text(value: &Option<String>) -> JsonValue {
    value.as_deref().map_or(JsonValue::Null, JsonValue::from)
}

fn texts(all: &[String]) -> JsonValue {
    JsonValue::Array(all.iter().map(|s| JsonValue::from(s.as_str())).collect())
}

impl Row {
    pub(super) fn new(path: &str) -> Row {
        Row {
            path: path.to_owned(),
            state: RowState::NotProtected,
            verification: Verification::NotChecked,
            reason: None,
            name: None,
            workspace_id: None,
            checkpoint: None,
            saved_at: None,
            left_out: Vec::new(),
            detached_at: None,
            held: None,
        }
    }

    pub(super) fn protected(mut self) -> Row {
        self.state = RowState::Protected;
        self
    }

    pub(super) fn refused(mut self, why: &str) -> Box<Row> {
        self.state = RowState::NotProtected;
        self.reason = Some(why.to_owned());
        Box::new(self)
    }

    pub(super) fn left_alone(mut self, why: &str) -> Box<Row> {
        self.state = RowState::LeftAlone;
        self.reason = Some(why.to_owned());
        Box::new(self)
    }

    pub(super) fn failed(self, tree: &Path, err: &CheckpointError) -> Box<Row> {
        if staging::gone(tree) {
            return self.refused("it went away while ckpt looked at it");
        }
        self.refused(&format!("{} [{}]", err.message, err.code))
    }

    /// The worktree is the workspace `record`.
    pub(super) fn is_of(&mut self, registry: &Registry, record: &Record) {
        self.name = Some(record.name.clone());
        self.workspace_id = Some(record.workspace_id.clone());
        (self.checkpoint, self.saved_at) = last_save(registry, record).unzip();
    }

    pub fn to_json(&self) -> JsonObject {
        let (verification, at) = match &self.verification {
            Verification::NotChecked => ("not_checked", JsonValue::Null),
            Verification::Verified(at) => ("verified", JsonValue::from(at.as_str())),
            Verification::Failed => ("failed", JsonValue::Null),
        };
        let held = self.held.map_or(JsonValue::Null, JsonValue::Bool);
        JsonObject::from([
            ("path", JsonValue::from(self.path.as_str())),
            ("state", JsonValue::from(self.state.word())),
            ("verification", JsonValue::from(verification)),
            ("verified_at", at),
            ("reason", text(&self.reason)),
            ("name", text(&self.name)),
            ("workspace_id", text(&self.workspace_id)),
            ("checkpoint", text(&self.checkpoint)),
            ("saved_at", text(&self.saved_at)),
            ("left_out", texts(&self.left_out)),
            ("detached_at", text(&self.detached_at)),
            ("commit_held", held),
        ])
    }
}

/// What a run saw of a workspace when it saved it.
#[derive(Debug, Clone)]
pub(super) struct Saw {
    pub checkpoint: String,
    pub saved_at: String,
    pub left_out: Vec<String>,
    /// Of the look before the save. `None`: not one to rely on.
    pub digest: Option<String>,
    /// What the save left out by a rule, in short.
    pub rules: String,
}

/// The file that a run writes when it is done. It is only to compare with, and
/// can go: the next run then saves everything again.
#[derive(Debug, Default)]
pub(super) struct Seen {
    /// When the last run over all worktrees of a repository began.
    pub runs: BTreeMap<String, String>,
    /// By workspace.
    pub saves: BTreeMap<String, Saw>,
}

impl Seen {
    /// Empty where there is none, or none that this ckpt can read.
    pub fn read(registry: &Registry) -> Seen {
        let parsed = || {
            let store = PlatformRootedDir::open(registry.store()).ok()?;
            let bytes = store.read_file_bounded(&format!("{REGISTRY_DIR}/{FILE}"), BUDGET);
            let value = parse_json_bytes(&bytes.ok()??).ok()?;
            let o = value.as_object()?;
            (o.get("schema")?.as_int()? == SCHEMA).then_some(())?;
            let runs = o.get("runs")?.as_object()?.iter();
            let runs = runs.map(|(of, at)| Some((of.to_string(), at.as_str()?.to_owned())));
            let saves = o.get("saves")?.as_object()?.iter();
            let saves = saves.map(|(id, saw)| Some((id.to_string(), Saw::from_json(saw)?)));
            Some(Seen {
                runs: runs.collect::<Option<_>>()?,
                saves: saves.collect::<Option<_>>()?,
            })
        };
        parsed().unwrap_or_default()
    }

    pub fn write(&self, registry: &Registry) -> Result<(), CheckpointError> {
        let mut runs = JsonObject::new();
        for (of, at) in &self.runs {
            runs.set(of, JsonValue::from(at.as_str()));
        }
        let mut saves = JsonObject::new();
        for (id, saw) in &self.saves {
            saves.set(id, saw.to_json());
        }
        let doc = JsonValue::Object(JsonObject::from([
            ("schema", JsonValue::Int(SCHEMA)),
            ("runs", JsonValue::Object(runs)),
            ("saves", JsonValue::Object(saves)),
        ]));
        let rel = format!("{REGISTRY_DIR}/{FILE}");
        PlatformRootedDir::open(registry.store())?
            .durable_write(&rel, &canonical_bytes(&doc)?, PublishOptions::DURABLE)
            .map(drop)
    }
}

impl Saw {
    fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("checkpoint", JsonValue::from(self.checkpoint.as_str())),
            ("saved_at", JsonValue::from(self.saved_at.as_str())),
            ("left_out", texts(&self.left_out)),
            ("digest", text(&self.digest)),
            ("rules", JsonValue::from(self.rules.as_str())),
        ]))
    }

    fn from_json(value: &JsonValue) -> Option<Saw> {
        let o = value.as_object()?;
        let text = |key: &str| o.get(key).and_then(JsonValue::as_str).map(str::to_owned);
        let texts = |key: &str| -> Option<Vec<String>> {
            let all = o.get(key)?.as_array()?.iter();
            all.map(|s| s.as_str().map(str::to_owned)).collect()
        };
        Some(Saw {
            checkpoint: text("checkpoint")?,
            saved_at: text("saved_at")?,
            left_out: texts("left_out")?,
            digest: text("digest"),
            rules: text("rules")?,
        })
    }
}
