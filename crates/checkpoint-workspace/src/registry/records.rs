//! How each record and its parts are written to and read from JSON.

use super::*;

/// The id that the file `name` is the record of.
pub(crate) fn is_record_file(name: &str) -> Option<&str> {
    name.strip_suffix(".json").filter(|id| is_workspace_id(id))
}

pub(crate) fn is_workspace_id(name: &str) -> bool {
    let digits = name.strip_prefix("ws-").unwrap_or_default();
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

impl RecycleInfo {
    /// The checkpoint the rescue ended at.
    pub fn rescue_tip(&self) -> Option<&str> {
        self.rescue_checkpoints.last().map(String::as_str)
    }

    pub fn add_note(&mut self, note: &str) {
        self.note = Some(match self.note.take() {
            Some(old) if old.contains(note) => old,
            Some(old) => format!("{old}; then: {note}"),
            None => note.to_string(),
        });
    }

    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("op", JsonValue::from(self.op.as_str()));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set("into_id", JsonValue::from(self.into_id.as_str()));
        o.set("into_name", JsonValue::from(self.into_name.as_str()));
        o.set("rev", JsonValue::from(self.rev.as_str()));
        o.set("commit", JsonValue::from(self.commit.as_str()));
        o.set("checkpoint", JsonValue::from(self.checkpoint.as_str()));
        o.set("branch", opt(&self.branch));
        o.set("new_branch", JsonValue::Bool(self.new_branch));
        o.set("common_dir", JsonValue::from(self.common_dir.as_str()));
        o.set("staging", JsonValue::from(self.staging.as_str()));
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        o.set("rescue_checkpoints", strings_json(&self.rescue_checkpoints));
        o.set("saved_files", count(self.saved_files));
        o.set("saved_bytes", count(self.saved_bytes));
        o.set(
            "ignore_digest",
            JsonValue::from(self.ignore_digest.as_str()),
        );
        o.set(
            "git",
            self.git
                .as_ref()
                .map_or(JsonValue::Null, GitRecord::to_json),
        );
        o.set("dir_identity", JsonValue::from(self.dir_identity.as_str()));
        o.set("parent_identity", opt(&self.parent_identity));
        o.set("started_at", JsonValue::from(self.started_at.as_str()));
        o.set("finished_at", opt(&self.finished_at));
        o.set("removed", count(self.removed));
        o.set("written", count(self.written));
        o.set("kept", count(self.kept));
        o.set("note", opt(&self.note));
        if let Some(umask) = self.umask {
            o.set("umask", JsonValue::Int(i64::from(umask)));
        }
        if let Some(step) = &self.git_step {
            o.set("git_step", JsonValue::from(step.as_str()));
        }
        if self.no_sync {
            o.set("no_sync", JsonValue::Bool(true));
        }
        if !self.rewritten.is_empty() {
            o.set("rewritten", strings_json(&self.rewritten));
        }
        JsonValue::Object(o)
    }

    pub fn from_json(value: &JsonValue) -> Result<RecycleInfo, String> {
        let o = value.as_object().ok_or("recycle is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("recycle: missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        let number = |key: &str| -> u64 {
            o.get(key)
                .and_then(JsonValue::as_int)
                .and_then(|n| u64::try_from(n).ok())
                .unwrap_or(0)
        };
        let rescue_checkpoints = strings_from(o.get("rescue_checkpoints"), "recycle")?;
        if rescue_checkpoints.is_empty() {
            return Err("recycle: no rescue checkpoint".to_string());
        }
        Ok(RecycleInfo {
            op: req("op")?,
            phase: req("phase")?,
            into_id: req("into_id")?,
            into_name: req("into_name")?,
            rev: req("rev")?,
            commit: req("commit")?,
            checkpoint: req("checkpoint")?,
            branch: maybe("branch"),
            new_branch: o.get("new_branch") == Some(&JsonValue::Bool(true)),
            common_dir: req("common_dir")?,
            staging: req("staging")?,
            marker_nonce: req("marker_nonce")?,
            rescue_checkpoints,
            saved_files: number("saved_files"),
            saved_bytes: number("saved_bytes"),
            ignore_digest: req("ignore_digest")?,
            git: match o.get("git") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(GitRecord::from_json(value)?),
            },
            dir_identity: req("dir_identity")?,
            parent_identity: maybe("parent_identity"),
            started_at: req("started_at")?,
            finished_at: maybe("finished_at"),
            removed: number("removed"),
            written: number("written"),
            kept: number("kept"),
            note: maybe("note"),
            umask: o
                .get("umask")
                .and_then(JsonValue::as_int)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n <= 0o777),
            git_step: maybe("git_step"),
            no_sync: o.get("no_sync") == Some(&JsonValue::Bool(true)),
            rewritten: strings_from(o.get("rewritten"), "recycle")?,
        })
    }
}

impl ReclaimInfo {
    /// The checkpoints a restore must combine, oldest first.
    pub fn rescue_parts(&self) -> Vec<String> {
        if self.rescue_checkpoints.is_empty() {
            self.rescue_checkpoint.iter().cloned().collect()
        } else {
            self.rescue_checkpoints.clone()
        }
    }

    /// THE ONE WRITER of `rescue_checkpoint` once a reclaim is under way
    /// (review N1): record `tip` as the checkpoint the delete is verified
    /// against, keeping `rescue_checkpoints` ending with it. `whole`: nothing
    /// has been deleted yet, so `tip` alone is the rescue, and `totals` (its
    /// manifest's files and bytes, when known) become the saved counts.
    /// Otherwise `tip` is added after the earlier parts, which hold what was
    /// deleted before it was saved.
    pub fn record_rescue_tip(&mut self, tip: &str, whole: bool, totals: Option<(u64, u64)>) {
        let previous = self.rescue_checkpoint.replace(tip.to_string());
        if whole {
            self.rescue_checkpoints = vec![tip.to_string()];
            if let Some((files, bytes)) = totals {
                self.saved_files = files;
                self.saved_bytes = bytes;
            }
            return;
        }
        if self.rescue_checkpoints.is_empty() {
            self.rescue_checkpoints.extend(previous);
        }
        if self.rescue_checkpoints.last().map(String::as_str) != Some(tip) {
            self.rescue_checkpoints.retain(|c| c != tip);
            self.rescue_checkpoints.push(tip.to_string());
        }
    }

    /// Add `note` to what the record says, keeping what it said before
    /// (an earlier note can be the only account of a split rescue).
    pub fn add_note(&mut self, note: &str) {
        self.note = Some(match self.note.take() {
            Some(old) if old.contains(note) => old,
            Some(old) => format!("{old}; then: {note}"),
            None => note.to_string(),
        });
    }
}

pub(super) fn opt(value: &Option<String>) -> JsonValue {
    value.as_deref().map_or(JsonValue::Null, JsonValue::from)
}

/// The text of `key`, which need not be there. Of another type it is damage.
pub(super) fn text_or_null(o: &JsonObject, key: &str) -> Result<Option<String>, String> {
    match o.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Str(text)) => Ok(Some(text.to_owned())),
        Some(_) => Err(format!("`{key}` is not a string")),
    }
}

pub(super) fn strings_json(items: &[String]) -> JsonValue {
    JsonValue::Array(items.iter().map(|p| JsonValue::from(p.as_str())).collect())
}

pub(super) fn strings_from(value: Option<&JsonValue>, what: &str) -> Result<Vec<String>, String> {
    match value {
        None | Some(JsonValue::Null) => Ok(Vec::new()),
        Some(JsonValue::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<String>>>()
            .ok_or(format!("{what}: a list holds a non-string")),
        Some(_) => Err(format!("{what}: not a list")),
    }
}

impl Record {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set(
            "schema",
            JsonValue::Int(if self.session.as_ref().is_some_and(|s| s.boot.is_some()) {
                JOB_SESSION_SCHEMA
            } else if self.state == STATE_RESTORING
                || self.state == STATE_CREATING
                || self.state == STATE_RECYCLING
                || self.state == STATE_RECYCLED
            {
                RESTORING_SCHEMA
            } else {
                REGISTRY_SCHEMA
            }),
        );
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
        if self.released_at.is_some() {
            o.set("released_at", opt(&self.released_at));
        }
        if let Some(session) = &self.session {
            let mut value = JsonObject::from([
                ("unit", JsonValue::from(session.unit.as_str())),
                ("started_at", JsonValue::from(session.started_at.as_str())),
                ("runner", opt(&session.runner)),
                ("keep", JsonValue::Bool(session.keep)),
            ]);
            if let Some(boot) = &session.boot {
                value.set("boot", JsonValue::from(boot.as_str()));
            }
            o.set("session", JsonValue::Object(value));
        }
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        if let Some(reclaim) = &self.reclaim {
            o.set("reclaim", reclaim.to_json());
        }
        if let Some(restore) = &self.restore {
            o.set("restore", restore.to_json());
        }
        if let Some(create) = &self.create {
            o.set("create", create.to_json());
        }
        if let Some(recycle) = &self.recycle {
            o.set("recycle", recycle.to_json());
        }
        if let Some(from) = &self.recycled_from {
            o.set(
                "recycled_from",
                JsonValue::Object(JsonObject::from([
                    ("workspace_id", JsonValue::from(from.workspace_id.as_str())),
                    ("name", JsonValue::from(from.name.as_str())),
                    ("op", JsonValue::from(from.op.as_str())),
                ])),
            );
        }
        if let Some(worktree) = &self.worktree {
            o.set("worktree", worktree.to_json());
        }
        if let Some(store) = &self.store {
            o.set("store", JsonValue::from(store.as_str()));
        }
        JsonValue::Object(o)
    }

    /// Strict decode: wrong shape is an error string, not a guess.
    pub fn from_json(value: &JsonValue) -> Result<Record, String> {
        let o = value.as_object().ok_or("not a JSON object")?;
        let schema = o.get("schema").and_then(JsonValue::as_int);
        if schema != Some(REGISTRY_SCHEMA)
            && schema != Some(RESTORING_SCHEMA)
            && schema != Some(JOB_SESSION_SCHEMA)
        {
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
        let name = req("name")?;
        if reads_as_a_path(&name) {
            return Err(format!("the name `{name}` reads as a path"));
        }
        let base = o.get("base").and_then(JsonValue::as_object);
        let base_field = |key: &str| {
            base.and_then(|b| b.get(key))
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        };
        Ok(Record {
            workspace_id: req("workspace_id")?,
            name,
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
            released_at: text_or_null(o, "released_at")?,
            session: match o.get("session") {
                None | Some(JsonValue::Null) => None,
                Some(value) => {
                    let s = value.as_object().ok_or("session is not a JSON object")?;
                    let field = |key: &str| {
                        s.get(key)
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned)
                            .ok_or(format!("session: missing string field `{key}`"))
                    };
                    Some(Session {
                        unit: field("unit")?,
                        started_at: field("started_at")?,
                        runner: s
                            .get("runner")
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned),
                        boot: s.get("boot").and_then(JsonValue::as_str).map(str::to_owned),
                        keep: s.get("keep") == Some(&JsonValue::Bool(true)),
                    })
                }
            },
            marker_nonce: req("marker_nonce")?,
            store: maybe("store"),
            worktree: match o.get("worktree") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(WorktreeInfo::from_json(value)?),
            },
            reclaim: match o.get("reclaim") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(ReclaimInfo::from_json(value)?),
            },
            restore: match o.get("restore") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(RestoreInfo::from_json(value)?),
            },
            create: match o.get("create") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(CreateInfo::from_json(value)?),
            },
            recycle: match o.get("recycle") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(RecycleInfo::from_json(value)?),
            },
            recycled_from: match o.get("recycled_from") {
                None | Some(JsonValue::Null) => None,
                Some(value) => {
                    let f = value
                        .as_object()
                        .ok_or("recycled_from is not a JSON object")?;
                    let field = |key: &str| {
                        f.get(key)
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned)
                            .ok_or(format!("recycled_from: missing string field `{key}`"))
                    };
                    Some(RecycledFrom {
                        workspace_id: field("workspace_id")?,
                        name: field("name")?,
                        op: field("op")?,
                    })
                }
            },
        })
    }
}

impl CreateInfo {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("op", JsonValue::from(self.op.as_str()));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set("method", JsonValue::from(self.method.as_str()));
        o.set("rev", JsonValue::from(self.rev.as_str()));
        o.set("commit", JsonValue::from(self.commit.as_str()));
        o.set("branch", opt(&self.branch));
        o.set("new_branch", JsonValue::Bool(self.new_branch));
        o.set("common_dir", JsonValue::from(self.common_dir.as_str()));
        o.set("checkpoint", opt(&self.checkpoint));
        o.set("staging", opt(&self.staging));
        o.set("git_temp", opt(&self.git_temp));
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        o.set("started_at", JsonValue::from(self.started_at.as_str()));
        o.set("finished_at", opt(&self.finished_at));
        if let Some(register) = &self.register {
            o.set("register", register.to_json());
        }
        if let Some(synced) = self.tree_synced {
            o.set("tree_synced", JsonValue::Bool(synced));
        }
        if let Some(boot) = &self.boot_id {
            o.set("boot_id", JsonValue::from(boot.as_str()));
        }
        if let Some(at) = &self.tree_verified_at {
            o.set("tree_verified_at", JsonValue::from(at.as_str()));
        }
        if let Some(store) = &self.store {
            o.set("store", JsonValue::from(store.as_str()));
        }
        JsonValue::Object(o)
    }

    pub fn from_json(value: &JsonValue) -> Result<CreateInfo, String> {
        let o = value.as_object().ok_or("create is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("create: missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        Ok(CreateInfo {
            op: req("op")?,
            phase: req("phase")?,
            method: req("method")?,
            rev: req("rev")?,
            commit: req("commit")?,
            branch: maybe("branch"),
            new_branch: o.get("new_branch") == Some(&JsonValue::Bool(true)),
            common_dir: req("common_dir")?,
            checkpoint: maybe("checkpoint"),
            staging: maybe("staging"),
            git_temp: maybe("git_temp"),
            marker_nonce: req("marker_nonce")?,
            started_at: req("started_at")?,
            finished_at: maybe("finished_at"),
            register: RegisterInfo::read(o.get("register"))?,
            tree_synced: match o.get("tree_synced") {
                Some(JsonValue::Bool(synced)) => Some(*synced),
                _ => None,
            },
            boot_id: maybe("boot_id"),
            tree_verified_at: maybe("tree_verified_at"),
            store: maybe("store"),
        })
    }
}

impl RegisterInfo {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("private", JsonValue::from(self.private.as_str())),
            ("wid", JsonValue::from(self.wid.as_str())),
            (
                "manifest",
                JsonValue::Array(
                    self.manifest
                        .iter()
                        .map(|(n, d)| {
                            JsonValue::Array(vec![
                                JsonValue::from(n.as_str()),
                                JsonValue::from(d.as_str()),
                            ])
                        })
                        .collect(),
                ),
            ),
        ]))
    }

    fn read(value: Option<&JsonValue>) -> Result<Option<RegisterInfo>, String> {
        let Some(value) = value.filter(|v| **v != JsonValue::Null) else {
            return Ok(None);
        };
        let o = value.as_object().ok_or("register is not a JSON object")?;
        let s = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("register: missing string field `{key}`"))
        };
        let mut manifest = Vec::new();
        for row in o
            .get("manifest")
            .and_then(JsonValue::as_array)
            .ok_or("register: missing manifest")?
        {
            match row.as_array() {
                Some([JsonValue::Str(n), JsonValue::Str(d)]) => {
                    manifest.push((n.clone(), d.clone()))
                }
                _ => return Err("register: a manifest row is not [name, digest]".to_string()),
            }
        }
        Ok(Some(RegisterInfo {
            private: s("private")?,
            wid: s("wid")?,
            manifest,
        }))
    }
}

impl RestoreInfo {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("op", JsonValue::from(self.op.as_str()));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set("target", JsonValue::from(self.target.as_str()));
        o.set("name", JsonValue::from(self.name.as_str()));
        o.set("checkpoint", JsonValue::from(self.checkpoint.as_str()));
        o.set("checkpoints", strings_json(&self.checkpoints));
        if let Some(reclaim) = &self.from_reclaim {
            o.set("from_reclaim", reclaim.to_json());
        }
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        o.set("staging", strings_json(&self.staging));
        if !self.staging_left.is_empty() {
            o.set("staging_left", strings_json(&self.staging_left));
        }
        o.set("tree_identity", opt(&self.tree_identity));
        o.set("git_temp", opt(&self.git_temp));
        o.set("reclaim_op", opt(&self.reclaim_op));
        o.set("started_at", JsonValue::from(self.started_at.as_str()));
        o.set("restored_at", opt(&self.restored_at));
        o.set("git", opt(&self.git));
        o.set("note", opt(&self.note));
        if let Some(register) = &self.register {
            o.set("register", register.to_json());
        }
        JsonValue::Object(o)
    }

    pub fn from_json(value: &JsonValue) -> Result<RestoreInfo, String> {
        let o = value.as_object().ok_or("restore is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("restore: missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        let staging = strings_from(o.get("staging"), "restore: staging")?;
        Ok(RestoreInfo {
            op: req("op")?,
            phase: req("phase")?,
            target: req("target")?,
            name: req("name")?,
            checkpoint: req("checkpoint")?,
            checkpoints: strings_from(o.get("checkpoints"), "restore: checkpoints")?,
            from_reclaim: match o.get("from_reclaim") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(ReclaimInfo::from_json(value)?),
            },
            marker_nonce: req("marker_nonce")?,
            staging,
            staging_left: strings_from(o.get("staging_left"), "restore: staging_left")?,
            tree_identity: maybe("tree_identity"),
            git_temp: maybe("git_temp"),
            reclaim_op: maybe("reclaim_op"),
            started_at: req("started_at")?,
            restored_at: maybe("restored_at"),
            git: maybe("git"),
            note: maybe("note"),
            register: RegisterInfo::read(o.get("register"))?,
        })
    }

    /// Is this restore still under way (not finished, not abandoned)?
    pub fn in_progress(&self) -> bool {
        self.phase != RESTORE_DONE && self.phase != RESTORE_ABANDONED
    }
}

impl GitRecord {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("layout", JsonValue::from(self.layout.as_str())),
            ("branch", opt(&self.branch)),
            ("head", opt(&self.head)),
            ("common_dir", opt(&self.common_dir)),
            ("remote", opt(&self.remote)),
        ]))
    }

    pub fn from_json(value: &JsonValue) -> Result<GitRecord, String> {
        let o = value.as_object().ok_or("git is not a JSON object")?;
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        Ok(GitRecord {
            layout: maybe("layout").ok_or("git: missing string field `layout`")?,
            branch: maybe("branch"),
            head: maybe("head"),
            common_dir: maybe("common_dir"),
            remote: maybe("remote"),
        })
    }
}

pub(super) fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

impl ReclaimInfo {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("op", JsonValue::from(self.op.as_str()));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set("trash_path", JsonValue::from(self.trash_path.as_str()));
        o.set("dir_identity", opt(&self.dir_identity));
        o.set("ignore_digest", opt(&self.ignore_digest));
        o.set("delete_started", JsonValue::Bool(self.delete_started));
        if self.freeing_started {
            o.set("freeing_started", JsonValue::Bool(true));
        }
        o.set("history_snapshot", opt(&self.history_snapshot));
        o.set("gate_passed", JsonValue::Bool(self.gate_passed));
        o.set("rescue_checkpoint", opt(&self.rescue_checkpoint));
        o.set("started_at", JsonValue::from(self.started_at.as_str()));
        o.set("reclaimed_at", opt(&self.reclaimed_at));
        o.set("keep_branch", JsonValue::Bool(self.keep_branch));
        o.set("saved_files", count(self.saved_files));
        o.set("saved_bytes", count(self.saved_bytes));
        o.set("ignored_files", count(self.ignored_files));
        o.set("ignored_bytes", count(self.ignored_bytes));
        o.set(
            "bytes_freed",
            self.bytes_freed.map_or(JsonValue::Null, count),
        );
        o.set(
            "vcs_cleanup",
            self.vcs_cleanup
                .as_ref()
                .map_or(JsonValue::Null, VcsCleanup::to_json),
        );
        o.set("note", opt(&self.note));
        if let Some(streams) = &self.streams {
            o.set("streams", streams.to_json());
        }
        if self.due_at.is_some() {
            o.set("due_at", opt(&self.due_at));
        }
        if let Some(git) = &self.git {
            o.set("git", git.to_json());
        }
        if !self.rescue_checkpoints.is_empty() {
            o.set("rescue_checkpoints", strings_json(&self.rescue_checkpoints));
        }
        if self.parent_identity.is_some() {
            o.set("parent_identity", opt(&self.parent_identity));
        }
        if self.inside_workspace.is_some() {
            o.set("inside_workspace", opt(&self.inside_workspace));
        }
        JsonValue::Object(o)
    }

    pub fn from_json(value: &JsonValue) -> Result<ReclaimInfo, String> {
        let o = value.as_object().ok_or("reclaim is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("reclaim: missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        let number = |key: &str| -> Result<u64, String> {
            o.get(key)
                .and_then(JsonValue::as_int)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or(format!("reclaim: missing count field `{key}`"))
        };
        Ok(ReclaimInfo {
            op: req("op")?,
            phase: req("phase")?,
            trash_path: req("trash_path")?,
            dir_identity: maybe("dir_identity"),
            ignore_digest: maybe("ignore_digest"),
            delete_started: o.get("delete_started") == Some(&JsonValue::Bool(true)),
            freeing_started: o.get("freeing_started") == Some(&JsonValue::Bool(true)),
            history_snapshot: maybe("history_snapshot"),
            gate_passed: o.get("gate_passed") == Some(&JsonValue::Bool(true)),
            rescue_checkpoint: maybe("rescue_checkpoint"),
            started_at: req("started_at")?,
            reclaimed_at: maybe("reclaimed_at"),
            keep_branch: o.get("keep_branch") == Some(&JsonValue::Bool(true)),
            saved_files: number("saved_files")?,
            saved_bytes: number("saved_bytes")?,
            ignored_files: number("ignored_files")?,
            ignored_bytes: number("ignored_bytes")?,
            bytes_freed: o
                .get("bytes_freed")
                .and_then(JsonValue::as_int)
                .and_then(|n| u64::try_from(n).ok()),
            vcs_cleanup: match o.get("vcs_cleanup") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(VcsCleanup::from_json(value)?),
            },
            note: maybe("note"),
            streams: match o.get("streams") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(StreamRecord::from_json(value)?),
            },
            due_at: maybe("due_at"),
            git: match o.get("git") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(GitRecord::from_json(value)?),
            },
            rescue_checkpoints: strings_from(o.get("rescue_checkpoints"), "reclaim")?,
            parent_identity: maybe("parent_identity"),
            inside_workspace: maybe("inside_workspace"),
        })
    }
}

impl VcsCleanup {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("kind", JsonValue::from(self.kind.as_str())),
            ("admin_dir", JsonValue::from(self.admin_dir.as_str())),
            ("common_dir", JsonValue::from(self.common_dir.as_str())),
            (
                "gitdir_expect",
                JsonValue::from(self.gitdir_expect.as_str()),
            ),
            ("state", JsonValue::from(self.state.as_str())),
            ("detail", opt(&self.detail)),
        ]))
    }

    pub fn from_json(value: &JsonValue) -> Result<VcsCleanup, String> {
        let o = value
            .as_object()
            .ok_or("vcs_cleanup is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("vcs_cleanup: missing string field `{key}`"))
        };
        Ok(VcsCleanup {
            kind: req("kind")?,
            admin_dir: req("admin_dir")?,
            common_dir: req("common_dir")?,
            gitdir_expect: req("gitdir_expect")?,
            state: req("state")?,
            detail: o
                .get("detail")
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record of an older ckpt has no `rewritten`: nothing was.
    #[test]
    fn what_a_recycle_wrote_anew_is_kept_and_none_in_an_older_record() {
        let older = r#"{"op":"o","phase":"intent","into_id":"i","into_name":"n","rev":"r",
            "commit":"c","checkpoint":"","common_dir":"d","staging":"s","marker_nonce":"m",
            "rescue_checkpoints":["a"],"ignore_digest":"","dir_identity":"","started_at":"t"}"#;
        let older = checkpoint_format::parse_json(older).unwrap();
        let mut info = RecycleInfo::from_json(&older).unwrap();
        assert!(info.rewritten.is_empty());
        assert!(info
            .to_json()
            .as_object()
            .unwrap()
            .get("rewritten")
            .is_none());
        info.rewritten = vec!["keep/k.txt".to_string()];
        let again = RecycleInfo::from_json(&info.to_json()).unwrap();
        assert_eq!(again.rewritten, ["keep/k.txt"]);
    }
}
