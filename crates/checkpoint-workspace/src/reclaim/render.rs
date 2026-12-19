//! The reclaim and resume plans as JSON, and the records as users see them.

use super::*;

impl ReclaimPlan {
    /// Why the plan would be refused, as the verdict the CLI exits on:
    /// `ok`, `refused` or `cannot_tell`.
    pub fn verdict(&self) -> &'static str {
        if self.blockers.iter().any(|b| b.cannot_tell) {
            "cannot_tell"
        } else if self.blockers.is_empty() {
            "ok"
        } else {
            "refused"
        }
    }

    /// Every ignored root, sorted by path: the whole list of what is freed
    /// without rescue, which the human plan shortens and the JSON never does.
    pub fn ignored_by_path(&self) -> Vec<&crate::classify::IgnoredRoot> {
        let mut roots: Vec<&crate::classify::IgnoredRoot> = self
            .status
            .as_ref()
            .map(|s| s.classification.ignored_roots.iter().collect())
            .unwrap_or_default();
        roots.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(&a.path, &b.path));
        roots
    }

    /// The ignore file the policy came from, as a path, or `None` when no
    /// `.ckptignore` applies (the policy is then detected build output, or
    /// nothing is ignored: `policy.source` says which).
    pub fn policy_file(&self) -> Option<String> {
        let file = self.status.as_ref()?.policy.file.as_ref()?;
        Some(file.to_string_lossy().into_owned())
    }

    /// What the plan's `policy` row says: the ignore file, the detected build
    /// output, or that nothing is ignored.
    pub fn policy_basis(&self) -> String {
        match self.status.as_ref().map(|s| s.policy.source) {
            Some(crate::policy::PolicySource::Auto) => {
                "auto-detected build output: the directories listed above, which git ignores \
                 and their toolchain marked"
                    .to_string()
            }
            _ => self.policy_file().unwrap_or_else(|| {
                "no .ckptignore here and no build output detected: nothing is ignored, so \
                 nothing is freed unsaved"
                    .to_string()
            }),
        }
    }

    /// The valuable data the store will hold: every non-ignored file.
    pub fn saved_totals(&self) -> (u64, u64) {
        self.status.as_ref().map_or((0, 0), |s| {
            let c = &s.classification;
            (
                c.project_data.files + c.vcs_tracked.files,
                c.project_data.bytes + c.vcs_tracked.bytes,
            )
        })
    }

    /// The `ws reclaim --dry-run --json` document (schema 1).
    ///
    /// ```text
    /// { "schema": 1, "action": "reclaim", "dry_run": bool, "executed": false,
    ///   "verdict": "ok" | "refused" | "cannot_tell",
    ///   "workspace": { <registry record without marker_nonce> },
    ///   "head": "<workspace head>",
    ///   "rescue": { "state": "already_saved" | "new_checkpoint" | "first_save" | "unknown",
    ///               "checkpoint": "<id>"?, "added", "modified", "removed", "sample": [..],
    ///               "reason": ".."? },
    ///   "policy": { "source", "file", "inherited", "hash", .. },  // the .ckptignore used
    ///   "saved": { "files", "bytes" },              // held by the store afterwards
    ///   "classes": { "project_data": {..}, "vcs_tracked": {..} },
    ///   "ignored": { "files", "bytes", "roots", "largest": [..],     // freed, not rescued
    ///                "paths": [ { "path", "files", "bytes" } ],       // EVERY root, by path
    ///                "policy_file": "<.ckptignore path>" | null },
    ///   "vcs": { "kind": ..., ... }, "trash": "<path>", "keep_branch": bool,
    ///   "blockers": [ { "code", "message", "cannot_tell" } ] }
    /// ```
    pub fn to_json(&self, dry_run: bool) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("schema", JsonValue::Int(RECLAIM_SCHEMA));
        o.set("action", JsonValue::from("reclaim"));
        o.set("dry_run", JsonValue::Bool(dry_run));
        o.set("executed", JsonValue::Bool(false));
        o.set("verdict", JsonValue::from(self.verdict()));
        o.set("safety", legacy_safety());
        o.set("workspace", JsonValue::Object(public_record(&self.record)));
        o.set("head", JsonValue::from(self.head.as_str()));
        o.set("operation", JsonValue::from(self.op.as_str()));
        o.set("resumed_in_place", JsonValue::Bool(self.resumed_in_place));
        let mut rescue = JsonObject::new();
        match &self.rescue {
            RescueState::Already { checkpoint } => {
                rescue.set("state", JsonValue::from("already_saved"));
                rescue.set("checkpoint", JsonValue::from(checkpoint.as_str()));
            }
            RescueState::New {
                added,
                modified,
                removed,
                sample,
            } => {
                rescue.set("state", JsonValue::from("new_checkpoint"));
                rescue.set("added", count(*added));
                rescue.set("modified", count(*modified));
                rescue.set("removed", count(*removed));
                rescue.set(
                    "sample",
                    JsonValue::Array(sample.iter().map(|p| JsonValue::from(p.as_str())).collect()),
                );
            }
            RescueState::First => rescue.set("state", JsonValue::from("first_save")),
            RescueState::Unknown { reason } => {
                rescue.set("state", JsonValue::from("unknown"));
                rescue.set("reason", JsonValue::from(reason.as_str()));
            }
        }
        o.set("rescue", JsonValue::Object(rescue));
        let (files, bytes) = self.saved_totals();
        o.set("saved", totals(files, bytes));
        if let Some(status) = &self.status {
            let c = &status.classification;
            o.set("policy", status.policy.to_json());
            o.set(
                "classes",
                JsonValue::Object(JsonObject::from([
                    (
                        "project_data",
                        totals(c.project_data.files, c.project_data.bytes),
                    ),
                    (
                        "vcs_tracked",
                        totals(c.vcs_tracked.files, c.vcs_tracked.bytes),
                    ),
                ])),
            );
            o.set(
                "ignored",
                JsonValue::Object(JsonObject::from([
                    ("files", count(c.ignored.files)),
                    ("bytes", count(c.ignored.bytes)),
                    ("roots", count(c.ignored_roots.len() as u64)),
                    (
                        "paths",
                        JsonValue::Array(
                            self.ignored_by_path()
                                .into_iter()
                                .map(|row| {
                                    JsonValue::Object(JsonObject::from([
                                        ("path", JsonValue::from(row.path.as_str())),
                                        ("files", count(row.files)),
                                        ("bytes", count(row.bytes)),
                                    ]))
                                })
                                .collect(),
                        ),
                    ),
                    ("policy_file", text_or_null(self.policy_file().as_deref())),
                    (
                        "largest",
                        JsonValue::Array(
                            c.ignored_roots
                                .iter()
                                .take(5)
                                .map(|row| {
                                    JsonValue::Object(JsonObject::from([
                                        ("path", JsonValue::from(row.path.as_str())),
                                        ("files", count(row.files)),
                                        ("bytes", count(row.bytes)),
                                    ]))
                                })
                                .collect(),
                        ),
                    ),
                ])),
            );
        }
        o.set("vcs", vcs_json(&self.vcs, self.keep_branch));
        o.set(
            "trash",
            JsonValue::from(self.trash_path.to_string_lossy().as_ref()),
        );
        o.set("keep_branch", JsonValue::Bool(self.keep_branch));
        if let Some(streams) = &self.named_streams {
            o.set("named_streams", streams.to_json());
        }
        o.set(
            "blockers",
            JsonValue::Array(
                self.blockers
                    .iter()
                    .map(|b| {
                        let mut o = JsonObject::from([
                            ("code", JsonValue::from(b.code)),
                            ("message", JsonValue::from(b.message.as_str())),
                            ("cannot_tell", JsonValue::Bool(b.cannot_tell)),
                        ]);
                        // Only on Windows, only when a program is why:
                        // `holders` and `unanswered`.
                        if let Some(in_use) = &b.in_use {
                            in_use.describe_into(&mut o);
                        }
                        JsonValue::Object(o)
                    })
                    .collect(),
            ),
        );
        JsonValue::Object(o)
    }
}

impl ResumePlan {
    pub fn to_json(&self, dry_run: bool) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("schema", JsonValue::Int(RECLAIM_SCHEMA)),
            ("action", JsonValue::from("resume")),
            ("dry_run", JsonValue::Bool(dry_run)),
            ("executed", JsonValue::Bool(false)),
            ("verdict", JsonValue::from("ok")),
            ("safety", legacy_safety()),
            ("workspace", JsonValue::Object(public_record(&self.record))),
            (
                "location",
                JsonValue::from(match self.location {
                    Location::InTrash => "in_trash",
                    Location::Gone => "gone",
                }),
            ),
            ("note", JsonValue::from(self.note.as_str())),
            ("blockers", JsonValue::Array(Vec::new())),
        ]))
    }
}

/// The record as shown to users: everything but the marker nonce.
pub fn public_record(record: &Record) -> JsonObject {
    let mut object = record.to_json().into_object().unwrap_or_default();
    object.remove("marker_nonce");
    object
}

pub(super) fn vcs_json(vcs: &VcsReclaim, keep_branch: bool) -> JsonValue {
    let mut o = JsonObject::new();
    match vcs {
        VcsReclaim::None => o.set("kind", JsonValue::from("none")),
        VcsReclaim::Unsupported { kind, reason } => {
            o.set("kind", JsonValue::from("unsupported"));
            o.set("system", JsonValue::from(kind.as_str()));
            o.set("reason", JsonValue::from(reason.as_str()));
        }
        VcsReclaim::Unknown { reason } => {
            o.set("kind", JsonValue::from("unknown"));
            o.set("reason", JsonValue::from(reason.as_str()));
        }
        VcsReclaim::Git(git) => {
            o.set("kind", JsonValue::from("git"));
            o.set(
                "layout",
                JsonValue::from(match (git.storage, git.linked) {
                    (Storage::InsideTree, _) => "standalone_clone",
                    (Storage::Outside, true) => "linked_worktree",
                    (Storage::Outside, false) => "external_repository",
                }),
            );
            o.set("branch", text_or_null(git.branch.as_deref()));
            o.set("detached", JsonValue::Bool(git.detached));
            o.set("head", text_or_null(git.head.as_deref()));
            o.set("unpushed", count(git.unpushed_head));
            o.set("unpushed_all", count(git.unpushed_all));
            o.set("unheld", count(git.unheld_head));
            o.set("stashes", count(git.stashes));
            o.set("in_progress", text_or_null(git.in_progress));
            o.set(
                "repository",
                JsonValue::from(git.common_dir.to_string_lossy().as_ref()),
            );
            o.set(
                "commits_kept_in_repository",
                JsonValue::Bool(git.storage == Storage::Outside && git.unpushed_head > 0),
            );
            o.set("keep_branch", JsonValue::Bool(keep_branch));
            o.set(
                "removes_worktree_registration",
                JsonValue::Bool(git.storage == Storage::Outside && git.linked),
            );
        }
    }
    JsonValue::Object(o)
}
