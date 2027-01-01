use super::*;
use checkpoint_fs::process::{run_supervised, SuperviseError};
use std::collections::BTreeSet;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

fn next(root: &Path, op: &str, id: &str) -> String {
    match root.to_str().filter(|s| !s.chars().any(char::is_control)) {
        Some(path) => format!(
            "ckpt action {op} {id} --root {}",
            checkpoint_format::shell_quote(path)
        ),
        None => format!("ckpt action {op} {id} from the project directory"),
    }
}

fn now() -> String {
    checkpoint_store::init::iso_ms_utc(crate::mutations::now_epoch_ms() as i64)
}

fn damaged() -> CliError {
    fail(
        "action/damaged",
        "Unexpected action history. No changes made.",
    )
}

fn random_id() -> Result<String, CliError> {
    let mut bytes = [0; 16];
    // waits: a Linux kernel nonce, never a project path.
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(checkpoint_format::sha256_hex(&bytes)[..24].to_owned())
}

#[derive(Clone)]
pub(super) struct Action {
    pub id: String,
    pub before: String,
    pub policy: String,
    pub undone: BTreeSet<String>,
    pub revision: i64,
    doc: JsonObject,
}

impl Action {
    fn decode(doc: JsonObject) -> Result<Self, CliError> {
        let field = |k| doc.get(k).and_then(Value::as_str).ok_or_else(damaged);
        let undone = doc
            .get("undone")
            .and_then(Value::as_array)
            .ok_or_else(damaged)?
            .iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or_else(damaged))
            .collect::<Result<_, _>>()?;
        match field("state")? {
            "complete" | "reversing" => {
                field("after")?;
            }
            "pending" | "abandoned" if doc.get("after") == Some(&Value::Null) => (),
            _ => return Err(damaged()),
        }
        field("started")?;
        Ok(Self {
            id: field("id")?.to_owned(),
            before: field("before")?.to_owned(),
            policy: field("policy")?.to_owned(),
            undone,
            revision: doc
                .get("revision")
                .and_then(Value::as_int)
                .ok_or_else(damaged)?,
            doc,
        })
    }

    pub fn after(&self) -> Result<&str, CliError> {
        self.doc
            .get("after")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                fail(
                    "action/incomplete",
                    "Only the before save is available. Use action recover with before.",
                )
            })
    }
    pub fn target(&self) -> Option<&str> {
        self.doc.get("target").and_then(Value::as_str)
    }
    fn state(&self) -> &str {
        self.doc.get("state").and_then(Value::as_str).unwrap_or("")
    }
    fn json(&self) -> Value {
        let mut doc = self.doc.clone();
        doc.set(
            "undone",
            Value::Array(self.undone.iter().cloned().map(Value::from).collect()),
        );
        doc.set("revision", self.revision.into());
        doc.into()
    }
    fn line(&self) -> String {
        let task = self
            .doc
            .get("task")
            .and_then(Value::as_str)
            .map_or(String::new(), |t| format!(" {t:?}"));
        let start = self
            .doc
            .get("started")
            .and_then(Value::as_str)
            .unwrap_or("");
        let exit = self
            .doc
            .get("exit_code")
            .and_then(Value::as_int)
            .map_or(String::new(), |n| format!(" exit {n}"));
        let mut line = format!("{start}  {}  {}{exit}{task}", self.id, self.state());
        if let Some(path) = self.target() {
            line.push_str(&format!("  target {path:?}"));
        }
        if !self.undone.is_empty() {
            line.push_str(&format!("  undone {}", self.undone.len()));
        }
        line
    }
    // Reserve the revision and all path names durably before the executor
    // can touch the tree. This receipt is larger than either outcome.
    pub fn reversing(&self, paths: &[&str], direction: &str) -> Self {
        let mut pending = self.clone();
        pending.revision += 1;
        pending.doc.set("state", "reversing".into());
        pending.doc.set("direction", direction.into());
        pending.doc.set(
            "selected",
            Value::Array(paths.iter().map(|s| Value::from(*s)).collect()),
        );
        pending
    }
    fn resolve(&mut self, vault: &Vault, root: &Path, abandon: bool) -> Result<(), CliError> {
        vault.check(root)?;
        let _guard = checkpoint_verbs::interrupted::refuse_while_restore_open(
            &vault.store,
            "action/interrupted-restore",
        ).map_err(|mut e| {
            e.message = format!(
                "Inspect your saved files first. Review restore-files --abort --dry-run with --store {:?} before resolving this action.",
                vault.store,
            );
            e
        })?;
        if !abandon {
            capture::check_policy(root, &self.policy)?;
            let paths = self
                .doc
                .get("selected")
                .and_then(Value::as_array)
                .ok_or_else(damaged)?
                .iter()
                .map(|v| v.as_str().ok_or_else(damaged))
                .collect::<Result<Vec<_>, _>>()?;
            if paths.is_empty() {
                return Err(damaged());
            }
            // No files are written here. Reconstruct the redo set only for
            // exact before/after matches, once the restore journal is clear.
            let scan = checkpoint_verbs::action::reverse(
                &vault.store,
                root,
                &self.before,
                self.after()?,
                &paths,
                None,
            )?;
            for r in scan.rows {
                match r.state {
                    "already"=>{self.undone.insert(r.path);}
                    "ready"=>{self.undone.remove(&r.path);}
                    _=>return Err(fail(
            "action/uncertain",
            "A selected file matches neither save. Inspect both copies with action recover. Abandon discards only the pending reversal receipt.",
        )),
                }
            }
        }
        self.doc.remove("direction");
        self.doc.remove("selected");
        self.doc.set("state", "complete".into());
        Ok(())
    }
    fn close(&mut self, vault: &Vault, root: &Path, abandon: bool) -> Result<(), CliError> {
        if abandon {
            self.doc.set("state", "abandoned".into());
        } else {
            let (after, _) = capture::save(vault, root, Some(&self.policy))?;
            self.doc.set("after", after.into());
            self.doc.set("state", "complete".into());
        }
        self.doc.set("ended", now().into());
        self.doc.set("pending_reason", Value::Null);
        Ok(())
    }
}

pub(super) struct History {
    root: String,
    store: String,
    pub(super) actions: Vec<Action>,
}

impl History {
    pub(super) fn for_session(&self, session: &str) -> JsonObject {
        let key = checkpoint_format::sha256_hex(session.as_bytes());
        let mut rows = Vec::new();
        let mut total = 0u64;
        let mut pending = 0i64;
        let mut before_only = 0i64;
        for action in self
            .actions
            .iter()
            .rev()
            .filter(|a| a.doc.get("session_key").and_then(Value::as_str) == Some(key.as_str()))
        {
            total += 1;
            pending += i64::from(matches!(action.state(), "pending" | "reversing"));
            before_only += i64::from(matches!(action.state(), "pending" | "abandoned"));
            if rows.len() < 25 {
                rows.push(
                    JsonObject::from([
                        ("id", action.id.as_str().into()),
                        ("state", action.state().into()),
                        ("before", action.before.as_str().into()),
                        ("after", action.after().map_or(Value::Null, Value::from)),
                    ])
                    .into(),
                );
            }
        }
        JsonObject::from([
            ("linked", Value::Int(total as i64)),
            ("pending", pending.into()),
            ("before_only", before_only.into()),
            ("recent", Value::Array(rows)),
        ])
    }

    pub fn read(vault: &Vault, root: &Path) -> Result<Self, CliError> {
        let actions = match vault.read()? {
            None => Vec::new(),
            Some(doc) => doc
                .get("actions")
                .and_then(Value::as_array)
                .ok_or_else(damaged)?
                .iter()
                .map(|v| Action::decode(v.as_object().ok_or_else(damaged)?.clone()))
                .collect::<Result<_, _>>()?,
        };
        Ok(Self {
            root: text(root)?.into(),
            store: text(&vault.store)?.into(),
            actions,
        })
    }
    fn json(&self) -> JsonObject {
        JsonObject::from([
            ("root", self.root.clone().into()),
            (
                "actions",
                Value::Array(self.actions.iter().map(Action::json).collect()),
            ),
        ])
    }
    pub fn print(&self, p: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
        let mut lines = vec![format!("Actions in {:?}", self.root)];
        lines.extend(self.actions.iter().rev().map(Action::line));
        let mut doc = self.json();
        doc.set("store", self.store.clone().into());
        if self.actions.iter().any(|a| a.state() == "reversing") {
            lines.push(format!(
                "A reversal is pending. Run action finish <id> after writers stop. If a restore was interrupted, review restore-files --abort --dry-run with --store {:?} first.",
                self.store,
            ));
        }
        emit(p, &doc.into(), &lines, out)?;
        Ok(0)
    }
    pub fn get(&self, id: &str) -> Result<&Action, CliError> {
        self.actions.iter().find(|r| r.id == id).ok_or_else(|| {
            fail(
                "action/unknown",
                "Unknown action. Check ckpt action history for the exact ID.",
            )
        })
    }
    pub fn idle(&self) -> Result<(), CliError> {
        if let Some(row) = self
            .actions
            .iter()
            .find(|r| matches!(r.state(), "pending" | "reversing"))
        {
            return Err(fail(
                "action/pending",
                format!(
                    "Action {} is still pending. Stop writers before finish or abandon.",
                    row.id
                ),
            ));
        }
        Ok(())
    }
    pub fn replace(&mut self, vault: &Vault, row: Action) -> Result<(), CliError> {
        let slot = self
            .actions
            .iter_mut()
            .find(|r| r.id == row.id)
            .ok_or_else(damaged)?;
        *slot = row;
        vault.write(self.json())
    }
    pub fn close(
        &mut self,
        vault: &Vault,
        root: &Path,
        p: &ParsedArgs,
        out: &mut impl Write,
    ) -> Result<i32, CliError> {
        let mut row = self.get(&p.positional[1])?.clone();
        let abandon = p.positional[0] == "abandon";
        match row.state() {
            "pending" => row.close(vault, root, abandon)?,
            "reversing" => row.resolve(vault, root, abandon)?,
            _ => return Err(fail("action/closed", "That action already ended.")),
        }
        self.replace(vault, row.clone())?;
        emit(p, &row.json(), &[row.line()], out)?;
        Ok(0)
    }
    pub fn begin(
        &mut self,
        vault: &Vault,
        root: &Path,
        task: Option<&str>,
        hook: Option<String>,
        target: Option<&Path>,
        runner_session: Option<&str>,
    ) -> Result<Action, CliError> {
        self.idle()?;
        let target = target
            .map(|path| capture::check_target(root, &root.join(path)))
            .transpose()?;
        let id = random_id()?;
        let (before, policy) = capture::save(vault, root, None)?;
        let session = runner_session
            .map(|id| checkpoint_format::sha256_hex(id.as_bytes()))
            .or_else(|| crate::cleanup::agent::capture_session(root));
        let row = Action::decode(JsonObject::from([
            ("id", id.into()),
            ("session_key", session.map_or(Value::Null, Value::from)),
            ("hook", hook.map_or(Value::Null, Value::from)),
            ("target", target.map_or(Value::Null, Value::from)),
            ("state", "pending".into()),
            ("task", task.map_or(Value::Null, Value::from)),
            ("started", now().into()),
            ("ended", Value::Null),
            ("before", before.into()),
            ("after", Value::Null),
            ("policy", policy.into()),
            ("exit_code", Value::Null),
            ("pending_reason", Value::Null),
            ("revision", 0.into()),
            ("undone", Value::Array(Vec::new())),
        ]))?;
        self.actions.push(row.clone());
        vault.write(self.json())?;
        Ok(row)
    }

    pub fn end_hook(&mut self, vault: &Vault, root: &Path, key: &str) -> Result<(), CliError> {
        let mut row = self
            .actions
            .last()
            .filter(|a| {
                a.state() == "pending" && a.doc.get("hook").and_then(Value::as_str) == Some(key)
            })
            .ok_or_else(|| {
                fail(
                    "action/mismatched-hook",
                    "No pending action matches this tool call.",
                )
            })?
            .clone();
        row.close(vault, root, false)?;
        self.replace(vault, row)
    }

    pub fn start(
        &mut self,
        vault: &Vault,
        root: &Path,
        p: &ParsedArgs,
        out: &mut impl Write,
    ) -> Result<i32, CliError> {
        let row = self.begin(
            vault,
            root,
            p.flag("task"),
            None,
            p.flag("path").map(Path::new),
            None,
        )?;
        let id = &row.id;
        if p.positional[0] == "start" {
            emit(
                p,
                &row.json(),
                &[
                    row.line(),
                    format!("After the work stops, run {}", next(root, "finish", id)),
                ],
                out,
            )?;
            return Ok(0);
        }
        self.launch(vault, root, p, out, row)
    }
    fn launch(
        &mut self,
        vault: &Vault,
        root: &Path,
        p: &ParsedArgs,
        out: &mut impl Write,
        mut row: Action,
    ) -> Result<i32, CliError> {
        let mut cmd = Command::new(&p.rest[0]);
        cmd.args(&p.rest[1..]).current_dir(root);
        if p.flag_bool("json") {
            cmd.stdout(std::io::stderr().as_fd().try_clone_to_owned()?);
        } else {
            crate::emit::diagnostic(format_args!("ckpt: saved before action {}", row.id));
        }
        vault.check(root)?;
        let (status, drained) = match run_supervised(&mut cmd) {
            Ok(done) => done,
            Err(SuperviseError::BeforeSpawn(e)) => {
                row.close(vault, root, true)?;
                self.replace(vault, row)?;
                return Err(fail(
                    "action/spawn",
                    format!("Could not start the command ({e}). The before save was kept."),
                ));
            }
            Err(SuperviseError::Wait(e)) => {
                return Err(fail(
                    "action/wait",
                    format!(
                        "Could not confirm exit ({e}). Action {} remains pending.",
                        row.id
                    ),
                ))
            }
        };
        let code = status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
        let pending = if !drained {
            Some("background process may still be running")
        } else if status.signal().is_some() {
            Some("command ended by signal")
        } else {
            None
        };
        let incomplete = self.record_outcome(vault, root, &mut row, code, pending);
        let mut lines = vec![row.line()];
        if incomplete {
            lines.push(format!(
                "{}; inspect action history before finish or recover.",
                row.doc
                    .get("pending_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("final save pending")
            ));
        } else {
            lines.push(format!("Review with {}", next(root, "diff", &row.id)));
        }
        emit(p, &row.json(), &lines, out)?;
        Ok(if code == 0 && incomplete { 3 } else { code })
    }

    // The wrapped agent and a standalone action share the same receipt protocol.
    fn record_outcome(
        &mut self,
        vault: &Vault,
        root: &Path,
        row: &mut Action,
        code: i32,
        pending: Option<&'static str>,
    ) -> bool {
        row.doc.set("exit_code", i64::from(code).into());
        let pending = pending.or_else(|| {
            row.close(vault, root, false)
                .err()
                .map(|e| e.checkpoint().map_or("final save failed", |e| e.code))
        });
        row.doc
            .set("pending_reason", pending.map_or(Value::Null, Value::from));
        // The before receipt is durable even when the project vanished or
        // the disk filled up while the command ran. Never claim an after save
        // if publication of its receipt couldn't be confirmed.
        let saved = self.replace(vault, row.clone()).is_ok();
        if !saved {
            row.doc.set("state", "pending".into());
            row.doc.set("ended", Value::Null);
            row.doc.set("after", Value::Null);
            row.doc.set(
                "pending_reason",
                "could not confirm receipt publication".into(),
            );
        }
        pending.is_some() || !saved
    }
}

// Hold the action lock for the supervised command. This avoids a second
// supervisor, reinterpreting signal exits, and changing the job's cwd.
pub(crate) struct Recording {
    vault: Vault,
    log: History,
    row: Action,
}

impl Recording {
    pub(crate) fn start(root: &Path, session: &str) -> Result<Self, CliError> {
        capture::check_root(root)?;
        let vault = Vault::open(root, true)?;
        let mut log = History::read(&vault, root)?;
        let row = log.begin(&vault, root, None, None, None, Some(session))?;
        Ok(Self { vault, log, row })
    }

    pub(crate) fn id(&self) -> &str {
        &self.row.id
    }

    pub(crate) fn cancel(mut self, root: &Path) -> Result<(), CliError> {
        self.row.close(&self.vault, root, true)?;
        self.log.replace(&self.vault, self.row)
    }

    pub(crate) fn finish(mut self, root: &Path, code: i32, pending: Option<&'static str>) -> bool {
        self.log
            .record_outcome(&self.vault, root, &mut self.row, code, pending)
    }
}
