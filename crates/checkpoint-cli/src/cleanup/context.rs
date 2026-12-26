//! Optional, user-supplied observations. Never release a tree on this evidence.
use super::*;
use checkpoint_format::{parse_json_bytes, sha256_hex};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Signals {
    pub agent: Option<String>,
    pub session: Option<String>,
    pub pulls: Vec<(i64, String)>,
}

impl Signals {
    pub fn describe(&self, lines: &mut Vec<String>) {
        if let (Some(agent), Some(state)) = (&self.agent, &self.session) {
            lines.push(format!("    Reported session {agent:?}  ·  {state}"));
        }
        for (number, state) in &self.pulls {
            lines.push(format!(
                "    GitHub #{number}  ·  {state} (reported for this branch and commit)"
            ));
        }
    }

    pub fn json(&self, out: &mut JsonObject) {
        out.set("agent", view::text(&self.agent));
        out.set("session_state", view::text(&self.session));
        out.set(
            "pull_requests",
            Value::Array(
                self.pulls
                    .iter()
                    .map(|(n, state)| {
                        Value::Object(JsonObject::from([
                            ("number", Value::Int(*n)),
                            ("state", state.as_str().into()),
                        ]))
                    })
                    .collect(),
            ),
        );
    }
}

fn invalid() -> CliError {
    error("cli/usage", "invalid cleanup context. Use a schema 1 file with a matching absolute project path, sessions and pull_requests")
}

fn field<'a>(obj: &'a JsonObject, key: &str) -> Result<&'a str, CliError> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty() && v.len() <= 4096)
        .ok_or_else(invalid)
}

fn read(path: &str) -> Result<Vec<u8>, CliError> {
    let file = Path::new(path);
    let parent = file
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(invalid)?;
    let name = file
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(invalid)?;
    PlatformRootedDir::open(parent)?
        .read_file_bounded(name, ByteBudget::custom("cleanup context", 1024 * 1024))?
        .ok_or_else(invalid)
}

pub(super) struct Source {
    pub path: String,
    hash: String,
}

impl Source {
    pub fn unchanged(&self) -> Result<(), CliError> {
        if sha256_hex(&read(&self.path)?) != self.hash {
            return Err(error(
                "cleanup/changed",
                "session or pull request context changed. Preview again",
            ));
        }
        Ok(())
    }
}

impl Plan {
    pub fn with_context(mut self, parsed: &ParsedArgs) -> Result<Self, CliError> {
        let Some(path) = parsed.flag("context") else {
            return Ok(self);
        };
        let bytes = read(path)?;
        let hash = sha256_hex(&bytes);
        let data = parse_json_bytes(&bytes).map_err(|_| invalid())?;
        let doc = data.as_object().ok_or_else(invalid)?;
        let [repo] = self.projects.as_slice() else {
            return Err(invalid());
        };
        if doc.get("schema").and_then(Value::as_int) != Some(1)
            || Path::new(field(doc, "project")?) != repo.project.dir
        {
            return Err(invalid());
        }
        let mut sessions = BTreeMap::new();
        let mut pulls = BTreeMap::<_, Vec<_>>::new();
        let rows = |key| doc.get(key).and_then(Value::as_array).ok_or_else(invalid);
        for row in rows("sessions")? {
            let obj = row.as_object().ok_or_else(invalid)?;
            let tree = field(obj, "path")?;
            let state = field(obj, "state")?;
            let agent = field(obj, "agent")?;
            if !Path::new(tree).is_absolute()
                || !matches!(state, "active" | "ended" | "unknown")
                || agent.len() > 120
                || sessions
                    .insert(tree, (field(obj, "head")?, agent, state))
                    .is_some()
            {
                return Err(invalid());
            }
        }
        // These field names accept the JSON emitted by gh pr list directly.
        for row in rows("pull_requests")? {
            let obj = row.as_object().ok_or_else(invalid)?;
            let state = field(obj, "state")?;
            let n = obj
                .get("number")
                .and_then(Value::as_int)
                .filter(|n| *n > 0)
                .ok_or_else(invalid)?;
            let key = (field(obj, "headRefName")?, field(obj, "headRefOid")?);
            let group = pulls.entry(key).or_default();
            if !matches!(state, "OPEN" | "CLOSED" | "MERGED") || group.len() >= 32 {
                return Err(invalid());
            }
            group.push((n, state.to_owned()));
        }
        for row in &mut self.rows {
            if let Some((head, agent, state)) = sessions.get(row.path.as_str()).copied() {
                if row.head.as_deref() != Some(head) {
                    row.problem(
                        "cleanup/context-stale",
                        "session report names a different commit. Refresh the report",
                    );
                } else {
                    row.signals.agent = Some(agent.to_string());
                    row.signals.session = Some(state.to_string());
                    if state != "ended" {
                        row.problem(
                            "cleanup/session",
                            "session has no confirmed end in the supplied report",
                        );
                    }
                }
            }
            if let (Some(branch), Some(head)) = (row.branch.as_deref(), row.head.as_deref()) {
                if let Some(group) = pulls.get(&(branch, head)) {
                    row.signals.pulls.clone_from(group);
                }
            }
            // Omitting or replacing the context cannot replay an old selection.
            if let Some(id) = &mut row.selection {
                let bound = sha256_hex(format!("{hash}:{id}").as_bytes());
                *id = format!("tree-{}", &bound[..24]);
            }
        }
        self.context = Some(Source {
            path: path.to_owned(),
            hash,
        });
        Ok(self)
    }
}
