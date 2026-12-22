//! Durable restore-intent state, exact serialization, and inspection.

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::PlatformRootedDir;
use std::path::Path;

#[cfg(any(target_os = "macos", all(test, unix)))]
mod control;
#[cfg(target_os = "macos")]
pub(crate) use control::{inspect_control_at, open_control_at};

// THE DURABLE RESTORE INTENT — the FULL contract. These fields bind a
// resume to the prior rescue, plan,
// consequence, and consent; omitting any of them breaks crash-detectability.
// ---------------------------------------------------------------------------

pub const RESTORE_INTENT_FILE: &str = "restore-intent.json";
pub const RECORD_TYPE: &str = "checkpoint-restore-intent";

/// Durable phases START AT rescued: there is no "planned" intent on
/// disk — writing one would claim a rescue exists before it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePhase {
    Rescued,
    Deleting,
    Writing,
    Complete,
}

impl RestorePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            RestorePhase::Rescued => "rescued",
            RestorePhase::Deleting => "deleting",
            RestorePhase::Writing => "writing",
            RestorePhase::Complete => "complete",
        }
    }
    fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "rescued" => RestorePhase::Rescued,
            "deleting" => RestorePhase::Deleting,
            "writing" => RestorePhase::Writing,
            "complete" => RestorePhase::Complete,
            _ => return None,
        })
    }
}

/// What the operator was TOLD, recorded beside what was DONE.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AnnouncedTotals {
    pub count: u64,
    pub total_bytes: u64,
    pub overwrite_count: u64,
    pub overwrite_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreIntent {
    pub phase: RestorePhase,
    pub root: String,
    pub root_id: String,
    pub rescue_ref: String,
    pub rescue_head: Option<String>,
    pub announced: AnnouncedTotals,
    pub confirmed_unusual: bool,
    pub unusual_reasons: Vec<String>,
    pub planned_deletes: Vec<String>,
    pub planned_writes: Vec<String>,
    /// STRENGTHENING: binds the
    /// durable evidence to the exact plan identity. Absent on intents
    /// minted by the original JavaScript engine (optional on read; always
    /// written here).
    pub plan_digest: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// What the restore was FOR and every rescue copy taken on its behalf:
    /// the facts `--continue` and `--abort` act on. `None` on a record written
    /// by an engine that did not keep them (the original JavaScript engine,
    /// or a caller that did not say), which `--continue`/`--abort` refuse
    /// rather than guess at.
    pub lineage: Option<Lineage>,
}

/// The verbs whose interruption `--continue` and `--abort` can resolve.
pub const VERB_LOAD: &str = "load";
pub const VERB_TAKE: &str = "take";
pub const VERB_RESTORE_FILES: &str = "restore-files";

/// What the restore was FOR: the checkpoint it was moving the tree to. Written
/// by the verb, before anything is planned, from the same resolution the plan
/// used; read back by `--continue` (move to this) and `--abort` (the scope).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreTarget {
    /// `load`, `take` or `restore-files`: the verb whose flags resolve this.
    pub verb: String,
    /// The full id of the checkpoint record being restored from. Immutable:
    /// a head that has since moved does not change what this names.
    pub target_id: String,
    /// The head the person named (or the default head resolved to), if any.
    /// `load` needs it to move the pointer once the files are in place.
    pub target_head: Option<String>,
    /// What the person typed, for messages only; never resolved again.
    pub target_ref: String,
    /// Normalized, root-relative selectors. A missing scope denotes a
    /// whole-tree restore. Recovery keeps the saved selection.
    pub scope: Option<Vec<String>>,
    /// Effective spellings when recovery widened `scope` (for example,
    /// restoring a folding-volume rescue onto a case-sensitive root).
    pub resolved_scope: Option<Vec<String>>,
}

/// A rescue copy taken by a `--continue` or `--abort` pass (the tree as it
/// was just before that pass changed it, edits made while the restore was
/// wedged included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RescueNote {
    pub rescue_ref: String,
    pub rescue_head: Option<String>,
    pub rescue_id: Option<String>,
}

/// See [`RestoreIntent::lineage`].
///
/// The intent's own `rescue_ref` / `rescue_head` stay the ORIGINAL rescue (the
/// tree before the first restore began), however many passes follow, so
/// `--abort` always goes back to the same place. Every later rescue is listed
/// here so none is lost to garbage collection while the restore is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lineage {
    pub target: RestoreTarget,
    /// Full record id of the original rescue checkpoint; `None` when the
    /// directory held nothing to rescue.
    pub rescue_id: Option<String>,
    pub later_rescues: Vec<RescueNote>,
    /// 1 for the restore as first run; each `--continue`/`--abort` pass that
    /// reaches its own record adds one.
    pub attempt: u64,
    /// The durability barrier before `complete` is PENDING or FAILED: set,
    /// and recorded durably, just before a pass runs the barrier, and cleared
    /// only in its `complete` record. A record that still carries it is a
    /// pass stopped at or after the barrier (a writeback error such as EIO or
    /// ENOSPC, a crash, a signal): the tree's cached bytes may not be what is
    /// on disk, and a later `syncfs` will not report that error again
    /// (`errseq` has seen it), so the pass that finishes this restore
    /// rewrites every file from its source instead of trusting bytes that
    /// read correctly (docs/HAZARDS.md H132). Carried by every pass until one
    /// completes. Written only when true (`durability_unconfirmed`).
    pub durability_unconfirmed: bool,
    /// Namespace directory paths carried across interrupted macOS attempts.
    /// Their ancestors are derived at the barrier. `None` means no set was
    /// recorded; `Some([])` means the attempt has no directory work.
    pub durability_dirs: Option<Vec<String>>,
    /// `planned_writes` / `planned_deletes` were recorded with their resolved
    /// destination spellings (exact written leaf inside resolved parent).
    /// Written only when true; absent on older intents.
    pub resolved_planned_paths: bool,
    /// The patterns of the `.ckptignore` that was in the directory when the
    /// restore began: the restore may replace the file, and `--continue` and
    /// `--abort` leave alone what it named. Written only when there are any.
    pub current_ignore: Vec<String>,
}

impl Lineage {
    fn to_json(&self) -> Result<JsonValue, checkpoint_format::CheckpointError> {
        use checkpoint_format::{error::refusal as fmt_refusal, JsonObject};
        let jstr = |s: &str| JsonValue::from(s.to_string());
        let opt = |v: &Option<String>| v.as_deref().map(jstr).unwrap_or(JsonValue::Null);
        let attempt = i64::try_from(self.attempt).map_err(|_| {
            fmt_refusal(
                "restore/consequence-out-of-range",
                "attempt count exceeds the safe integer range",
                JsonObject::new(),
            )
        })?;
        let mut o = JsonObject::new();
        o.set("verb", jstr(&self.target.verb));
        o.set("target_id", jstr(&self.target.target_id));
        o.set("target_head", opt(&self.target.target_head));
        o.set("target_ref", jstr(&self.target.target_ref));
        o.set(
            "scope",
            match &self.target.scope {
                None => JsonValue::Null,
                Some(paths) => JsonValue::Array(paths.iter().map(|p| jstr(p)).collect()),
            },
        );
        if let Some(paths) = &self.target.resolved_scope {
            o.set(
                "resolved_scope",
                JsonValue::Array(paths.iter().map(|p| jstr(p)).collect()),
            );
        }
        o.set("rescue_id", opt(&self.rescue_id));
        o.set(
            "later_rescues",
            JsonValue::Array(
                self.later_rescues
                    .iter()
                    .map(|n| {
                        let mut r = JsonObject::new();
                        r.set("rescue_ref", jstr(&n.rescue_ref));
                        r.set("rescue_head", opt(&n.rescue_head));
                        r.set("rescue_id", opt(&n.rescue_id));
                        JsonValue::Object(r)
                    })
                    .collect(),
            ),
        );
        o.set("attempt", JsonValue::Int(attempt));
        if self.durability_unconfirmed {
            o.set("durability_unconfirmed", JsonValue::Bool(true));
        }
        if let Some(dirs) = &self.durability_dirs {
            o.set(
                "durability_dirs",
                JsonValue::Array(dirs.iter().map(|p| jstr(p)).collect()),
            );
        }
        if self.resolved_planned_paths {
            o.set("resolved_planned_paths", JsonValue::Bool(true));
        }
        if !self.current_ignore.is_empty() {
            o.set(
                "current_ignore",
                JsonValue::Array(self.current_ignore.iter().map(|p| jstr(p)).collect()),
            );
        }
        Ok(JsonValue::Object(o))
    }

    fn try_from(value: &JsonValue) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "intent.lineage is not an object".to_string())?;
        let req = |name: &str| -> Result<String, String> {
            obj.get(name)
                .and_then(JsonValue::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("intent.lineage.{name} missing"))
        };
        let opt =
            |o: &checkpoint_format::JsonObject, name: &str| -> Result<Option<String>, String> {
                match o.get(name) {
                    Some(JsonValue::Null) => Ok(None),
                    Some(v) => v
                        .as_str()
                        .map(|s| Some(s.to_string()))
                        .ok_or_else(|| format!("intent.lineage.{name} is neither string nor null")),
                    None => Err(format!("intent.lineage.{name} absent")),
                }
            };
        let verb = req("verb")?;
        if ![VERB_LOAD, VERB_TAKE, VERB_RESTORE_FILES].contains(&verb.as_str()) {
            return Err(format!(
                "intent.lineage.verb {verb:?} is not a restore verb"
            ));
        }
        let scope = match obj.get("scope") {
            None | Some(JsonValue::Null) => None,
            Some(value @ JsonValue::Array(rows)) => {
                let paths = rows
                    .iter()
                    .map(|row| {
                        row.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| "intent.lineage.scope holds a non-string".to_string())
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                // The take verb validates its saved selectors against the
                // destination's boundaries and reports an invalid selection
                // with recovery instructions.
                if verb != VERB_TAKE {
                    let normalized =
                        checkpoint_history::normalize_scope_selectors(Some(value.clone()))
                            .map_err(|error| format!("intent.lineage.scope is invalid: {error}"))?;
                    if normalized.as_ref() != Some(&paths) {
                        return Err("intent.lineage.scope is not normalized".to_string());
                    }
                }
                Some(paths)
            }
            _ => return Err("intent.lineage.scope is not an array".to_string()),
        };
        if verb == VERB_TAKE && scope.is_none() {
            return Err("intent.lineage.scope missing for take".to_string());
        }
        let resolved_scope = scope::parse_resolved_scope(obj, scope.as_deref(), &verb)?;
        let later = obj
            .get("later_rescues")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| "intent.lineage.later_rescues missing or not an array".to_string())?
            .iter()
            .map(|row| {
                let r = row
                    .as_object()
                    .ok_or_else(|| "intent.lineage.later_rescues holds a non-object".to_string())?;
                Ok(RescueNote {
                    rescue_ref: r
                        .get("rescue_ref")
                        .and_then(JsonValue::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| "later rescue has no rescue_ref".to_string())?,
                    rescue_head: opt(r, "rescue_head")?,
                    rescue_id: opt(r, "rescue_id")?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let attempt = match obj.get("attempt").and_then(JsonValue::as_int) {
            Some(n) if n >= 1 => n as u64,
            _ => return Err("intent.lineage.attempt is not a positive integer".to_string()),
        };
        Ok(Lineage {
            target: RestoreTarget {
                verb,
                target_id: req("target_id")?,
                target_head: opt(obj, "target_head")?,
                target_ref: req("target_ref")?,
                scope,
                resolved_scope,
            },
            rescue_id: opt(obj, "rescue_id")?,
            later_rescues: later,
            attempt,
            durability_unconfirmed: match obj.get("durability_unconfirmed") {
                None => false,
                Some(JsonValue::Bool(failed)) => *failed,
                Some(_) => {
                    return Err("intent.lineage.durability_unconfirmed is not a boolean".to_string())
                }
            },
            durability_dirs: match obj.get("durability_dirs") {
                None => None,
                Some(JsonValue::Array(dirs)) => Some(
                    dirs.iter()
                        .map(|dir| {
                            let dir = dir
                                .as_str()
                                .ok_or("intent.lineage.durability_dirs entry is not a string")?;
                            if !dir.is_empty() {
                                checkpoint_fs::validate_rel_path(dir)
                                    .map_err(|error| error.to_string())?;
                            }
                            Ok(dir.to_string())
                        })
                        .collect::<Result<Vec<_>, String>>()?,
                ),
                Some(_) => return Err("intent.lineage.durability_dirs is not an array".into()),
            },
            resolved_planned_paths: match obj.get("resolved_planned_paths") {
                None => false,
                Some(JsonValue::Bool(v)) => *v,
                Some(_) => {
                    return Err("intent.lineage.resolved_planned_paths is not a boolean".into())
                }
            },
            current_ignore: scope::parse_current_ignore(obj)?,
        })
    }
}

impl RestoreIntent {
    /// Key order is the pinned order EXACTLY — byte parity
    /// with JSON.stringify(intent, null, 2) depends on insertion order.
    /// FALLIBLE NUMERICS: out-of-range totals refuse rather than wrap.
    pub fn to_json(&self) -> Result<JsonValue, checkpoint_format::CheckpointError> {
        use checkpoint_format::{error::refusal as fmt_refusal, JsonObject, JsonValue};
        let jstr = |s: &str| JsonValue::from(s.to_string());
        let int = |v: u64| -> Result<JsonValue, checkpoint_format::CheckpointError> {
            i64::try_from(v).map(JsonValue::Int).map_err(|_| {
                fmt_refusal(
                    "restore/consequence-out-of-range",
                    format!("announced total {v} exceeds the safe integer range"),
                    JsonObject::new(),
                )
            })
        };
        let opt = |v: &Option<String>| v.as_deref().map(jstr).unwrap_or(JsonValue::Null);
        let arr = |v: &[String]| JsonValue::Array(v.iter().map(|s| jstr(s)).collect());
        let mut o = JsonObject::new();
        o.set("record_type", jstr(RECORD_TYPE));
        o.set("root", jstr(&self.root));
        o.set("root_id", jstr(&self.root_id));
        o.set("rescue_ref", jstr(&self.rescue_ref));
        o.set("rescue_head", opt(&self.rescue_head));
        o.set("phase", jstr(self.phase.as_str()));
        let mut announced = JsonObject::new();
        announced.set("count", int(self.announced.count)?);
        announced.set("total_bytes", int(self.announced.total_bytes)?);
        announced.set("overwrite_count", int(self.announced.overwrite_count)?);
        announced.set("overwrite_bytes", int(self.announced.overwrite_bytes)?);
        o.set("announced", JsonValue::Object(announced));
        o.set("confirmed_unusual", JsonValue::Bool(self.confirmed_unusual));
        o.set("unusual_reasons", arr(&self.unusual_reasons));
        o.set("planned_deletes", arr(&self.planned_deletes));
        o.set("planned_writes", arr(&self.planned_writes));
        o.set("plan_digest", opt(&self.plan_digest));
        o.set("started_at", jstr(&self.started_at));
        if self.phase == RestorePhase::Complete {
            o.set(
                "finished_at",
                self.finished_at
                    .as_deref()
                    .map(jstr)
                    .unwrap_or(JsonValue::Null),
            );
        }
        if let Some(lineage) = &self.lineage {
            o.set("lineage", lineage.to_json()?);
        }
        Ok(JsonValue::Object(o))
    }

    fn try_from(value: &JsonValue) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "intent is not a JSON object".to_string())?;
        match obj.get("record_type").and_then(JsonValue::as_str) {
            Some(RECORD_TYPE) => {}
            other => return Err(format!("record_type is {other:?}, not {RECORD_TYPE:?}")),
        }
        let phase = obj
            .get("phase")
            .and_then(JsonValue::as_str)
            .and_then(RestorePhase::from_str)
            .ok_or_else(|| "intent.phase missing or unknown".to_string())?;
        let str_field = |name: &str| {
            obj.get(name)
                .and_then(JsonValue::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("intent.{name} missing"))
        };
        let str_vec = |name: &str| -> Result<Vec<String>, String> {
            let arr = obj
                .get(name)
                .and_then(JsonValue::as_array)
                .ok_or_else(|| format!("intent.{name} missing or not an array"))?;
            arr.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("intent.{name} holds a non-string member"))
                })
                .collect()
        };
        // STRICT EVIDENCE: a syntactically valid record with
        // missing or damaged safety facts is UNREADABLE — never a valid
        // intent with invented zeros, empty arrays, or false consent.
        let announced_obj = obj
            .get("announced")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| "intent.announced missing or not an object".to_string())?;
        let total_of = |name: &str| -> Result<u64, String> {
            match announced_obj.get(name) {
                Some(v) => match v.as_int() {
                    Some(n) if n >= 0 => Ok(n as u64),
                    _ => Err(format!(
                        "intent.announced.{name} is not a non-negative integer"
                    )),
                },
                None => Err(format!("intent.announced.{name} absent")),
            }
        };
        let confirmed_unusual = obj
            .get("confirmed_unusual")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| "intent.confirmed_unusual missing or not a boolean".to_string())?;
        // PHASE-CONSISTENT TIMESTAMPS: complete intents carry finished_at;
        // non-complete intents must not.
        let finished_at = match phase {
            RestorePhase::Complete => Some(
                obj.get("finished_at")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| "complete intent has no finished_at".to_string())?,
            ),
            _ => match obj.get("finished_at") {
                None | Some(JsonValue::Null) => None,
                Some(other) => {
                    return Err(format!("non-complete intent carries finished_at {other:?}"))
                }
            },
        };
        Ok(RestoreIntent {
            phase,
            root: str_field("root")?,
            root_id: str_field("root_id")?,
            rescue_ref: str_field("rescue_ref")?,
            // rescue_head is string-or-null, but must be PRESENT.
            rescue_head: match obj.get("rescue_head") {
                Some(JsonValue::Null) => None,
                Some(v) => {
                    Some(v.as_str().map(str::to_string).ok_or_else(|| {
                        "intent.rescue_head is neither string nor null".to_string()
                    })?)
                }
                None => return Err("intent.rescue_head absent".to_string()),
            },
            announced: AnnouncedTotals {
                count: total_of("count")?,
                total_bytes: total_of("total_bytes")?,
                overwrite_count: total_of("overwrite_count")?,
                overwrite_bytes: total_of("overwrite_bytes")?,
            },
            confirmed_unusual,
            unusual_reasons: str_vec("unusual_reasons")?,
            planned_deletes: str_vec("planned_deletes")?,
            planned_writes: str_vec("planned_writes")?,
            started_at: str_field("started_at")?,
            // Optional on read for interop with intents written by the
            // original JavaScript engine; this writer
            // always records it.
            plan_digest: match obj.get("plan_digest") {
                None | Some(JsonValue::Null) => None,
                Some(v) => {
                    Some(v.as_str().map(str::to_string).ok_or_else(|| {
                        "intent.plan_digest is neither string nor null".to_string()
                    })?)
                }
            },
            finished_at,
            lineage: match obj.get("lineage") {
                None => None,
                Some(v) => Some(Lineage::try_from(v)?),
            },
        })
    }
}

/// Structural consistency of phase and timestamps:
/// complete ⇔ finished_at present. Serialization silently dropping a
/// non-complete finished_at — or writing null for a complete one — would
/// manufacture evidence the strict reader then rejects.
impl RestoreIntent {
    pub fn validate(&self) -> Result<(), String> {
        match (self.phase, &self.finished_at) {
            (RestorePhase::Complete, Some(_)) => Ok(()),
            (RestorePhase::Complete, None) => Err("complete intent has no finished_at".to_string()),
            (_, Some(_)) => Err("non-complete intent carries finished_at".to_string()),
            (_, None) => Ok(()),
        }
    }
}

/// THE SEMANTIC INSPECTION: callers must NOT have
/// to reinterpret the phase themselves. Every readable non-complete intent
/// is Incomplete — the precise illegal state a fresh restore must refuse
/// over — and the type makes forgetting that impossible.
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreInspection {
    None,
    Incomplete(Box<RestoreIntent>),
    Complete(Box<RestoreIntent>),
    Unreadable { reason: String },
}

impl RestoreInspection {
    /// A fresh restore may start ONLY from a clean slate. STRENGTHENED over
    /// the original engine (deliberately): an UNREADABLE
    /// record blocks too — a corrupt intent may be an interrupted
    /// destructive restore whose rescue ref is the only recovery evidence,
    /// and starting fresh could overwrite it. Repair or recover explicitly
    /// before proceeding.
    pub fn blocks_fresh_restore(&self) -> bool {
        matches!(
            self,
            RestoreInspection::Incomplete(_) | RestoreInspection::Unreadable { .. }
        )
    }

    pub fn phase(&self) -> Option<RestorePhase> {
        match self {
            RestoreInspection::Incomplete(i) | RestoreInspection::Complete(i) => Some(i.phase),
            _ => None,
        }
    }
}

/// Record an intent phase durably (two-space JSON + trailing newline).
/// On macOS the parent is the existing store root, and the control
/// directory is opened or created relative to that root. REFUSES to write
/// internally inconsistent evidence: the strict reader must
/// never be the only line of defense against a caller constructing
/// Complete-without-finished_at or Rescued-with-finished_at.
/// TYPED FAILURE: the recorded refusal keeps its
/// checkpoint code (e.g. restore/consequence-out-of-range) — never
/// flattened into an opaque io error.
///
/// CAPABILITY NOTE: this is NOT a live-tree
/// mutation door — the handle opened here is over the CONTROL DIRECTORY
/// (store-adjacent bookkeeping, path supplied by the executor), never the
/// witnessed project root, and it writes exactly one pinned file
/// (`restore-intent.json`). It grants nothing against any LiveTreeAuthority.
pub fn record_intent(
    control_dir: &std::path::Path,
    intent: &RestoreIntent,
) -> Result<(), checkpoint_format::CheckpointError> {
    use checkpoint_format::error::refusal as fmt_refusal;
    if let Err(why) = intent.validate() {
        return Err(fmt_refusal(
            "restore/intent-inconsistent",
            format!("refusing to record inconsistent restore intent: {why}"),
            checkpoint_format::JsonObject::new(),
        ));
    }
    let rooted = open_control_dir(control_dir)?;
    record_intent_at(&rooted, intent)
}

/// Open the control directory for a caller that didn't supply a held guard.
pub(crate) fn open_control_dir(path: &Path) -> Result<PlatformRootedDir, CheckpointError> {
    #[cfg(target_os = "macos")]
    {
        (|| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    checkpoint_fs::error::path_invalid(
                        &path.to_string_lossy(),
                        "expected a control directory name",
                    )
                })?;
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let store = PlatformRootedDir::open(parent)?;
            open_control_at(&store, name)
        })()
        .map_err(intent_record_failed)
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::create_dir_all(path).map_err(intent_record_failed)?;
        PlatformRootedDir::open(path).map_err(intent_record_failed)
    }
}

pub(crate) fn intent_record_failed(error: impl std::fmt::Display) -> CheckpointError {
    checkpoint_format::error::refusal(
        "restore/intent-record-failed",
        error.to_string(),
        JsonObject::new(),
    )
}

/// [`record_intent`] through an already held control directory: the record
/// is published relative to `control` (staged and renamed inside it), never
/// through a path that could now lead somewhere else. The restore executor
/// writes every phase of its record this way, through the `restore/` its
/// caller's exclusive guard was taken in (docs/HAZARDS.md R19).
pub fn record_intent_at(
    control: &PlatformRootedDir,
    intent: &RestoreIntent,
) -> Result<(), CheckpointError> {
    use checkpoint_fs::PublishOptions;

    write_intent(intent, |text| {
        control.durable_write(RESTORE_INTENT_FILE, text, PublishOptions::DURABLE)?;
        Ok(())
    })
}

/// Publish Complete after the live-tree barrier has succeeded. A failure
/// after the rename can roll the record back to the durable Writing phase
/// on crash, so the caller reports success with a warning in that case.
#[cfg(target_os = "macos")]
pub(crate) fn record_completed_intent(
    control: &PlatformRootedDir,
    intent: &RestoreIntent,
    aborting: bool,
) -> Result<(), CheckpointError> {
    use checkpoint_format::late_warnings::{record_late_warning, LateWarning};

    write_intent(intent, |text| {
        control.publish_synced_file_at_root(RESTORE_INTENT_FILE, text)
    })?;
    if let Err(error) = control.sync_held_directory() {
        let resolution = if aborting {
            Resolution::Abort
        } else {
            Resolution::Continue
        };
        let mut detail = JsonObject::from([("cause", JsonValue::from(error.code))]);
        let recovery = match &intent.lineage {
            Some(lineage)
                if [VERB_LOAD, VERB_TAKE, VERB_RESTORE_FILES]
                    .contains(&lineage.target.verb.as_str()) =>
            {
                let command =
                    resolution.render_for(&lineage.target.verb, intent, &["--yes"], false);
                detail.set("recover_flag", JsonValue::from(resolution.flag()));
                detail.set("recover", JsonValue::from(command.plain()));
                command.describe(|code| {
                    format!(
                        "If a crash brings back an interrupted restore, run {code} to finish it"
                    )
                })
            }
            _ => "If a crash brings back an interrupted restore, see the interrupted-restore \
                  advice for manual recovery"
                .to_string(),
        };
        record_late_warning(LateWarning::Typed(checkpoint_format::error::refusal(
            "restore/intent-not-durable",
            format!(
                "the restore is durable, but its completion record may not survive a crash \
                 ({error}). {recovery}"
            ),
            detail,
        )));
    }
    Ok(())
}

fn write_intent(
    intent: &RestoreIntent,
    publish: impl FnOnce(&[u8]) -> Result<(), CheckpointError>,
) -> Result<(), CheckpointError> {
    use checkpoint_format::error::refusal as fmt_refusal;
    if let Err(why) = intent.validate() {
        return Err(fmt_refusal(
            "restore/intent-inconsistent",
            format!("refusing to record inconsistent restore intent: {why}"),
            checkpoint_format::JsonObject::new(),
        ));
    }
    let rendered = intent.to_json()?;
    let text = format!("{}\n", render_two_space(&rendered, 0));
    check_intent_size(intent, text.len())?;
    publish(text.as_bytes()).map_err(intent_record_failed)
}

pub(crate) fn preflight_intent_size(
    intent: &RestoreIntent,
) -> Result<(), checkpoint_format::CheckpointError> {
    let rendered = intent.to_json()?;
    // The record writer appends one trailing newline.
    check_intent_size(intent, render_two_space(&rendered, 0).len() + 1)
}

fn check_intent_size(
    intent: &RestoreIntent,
    encoded_bytes: usize,
) -> Result<(), checkpoint_format::CheckpointError> {
    check_intent_size_with_limit(
        intent,
        encoded_bytes,
        checkpoint_fs::ByteBudget::RESTORE_INTENT.bytes as usize,
    )
}

fn check_intent_size_with_limit(
    intent: &RestoreIntent,
    encoded_bytes: usize,
    limit: usize,
) -> Result<(), checkpoint_format::CheckpointError> {
    let mut largest = encoded_bytes;
    if intent.phase == RestorePhase::Rescued && encoded_bytes <= limit {
        // Check the later phases before the first live effect. Deleting and
        // Complete each grow the phase name by one byte. Writing may add
        // the pending flag, while Complete adds a timestamp and clears
        // both durability fields.
        let row_bytes = |key: &str, value: &JsonValue, depth: usize| {
            let indent = (depth + 1) * 2;
            indent
                + format!("\"{key}\": ").len()
                + render_two_space(value, depth + 1).len()
                + ",\n".len()
        };
        let pending = row_bytes("durability_unconfirmed", &JsonValue::Bool(true), 1);
        let mut complete = encoded_bytes
            + 1
            + row_bytes(
                "finished_at",
                &JsonValue::from(crate::execute::now_iso()),
                0,
            );
        largest += 1; // Deleting
        if let Some(lineage) = &intent.lineage {
            if lineage.durability_unconfirmed {
                complete -= pending;
            } else {
                largest = largest.max(encoded_bytes + pending);
            }
            // Only measure the omitted directory array when its removal
            // could make a near-limit completion record fit.
            if complete > limit {
                if let Some(dirs) = &lineage.durability_dirs {
                    let dirs = JsonValue::Array(
                        dirs.iter()
                            .map(|dir| JsonValue::from(dir.as_str()))
                            .collect(),
                    );
                    complete -= row_bytes("durability_dirs", &dirs, 1);
                }
            }
        }
        largest = largest.max(complete);
    }
    if largest > limit {
        return Err(checkpoint_format::error::refusal(
            "restore/intent-too-large",
            format!("the restore intent requires {largest} bytes, exceeding the {limit}-byte read limit"),
            checkpoint_format::JsonObject::from([
                ("bytes", JsonValue::Int(largest as i64)),
                ("limit", JsonValue::Int(limit as i64)),
            ]),
        ));
    }
    Ok(())
}

/// Inspect the control directory's intent state. ENOENT reads as none; a
/// torn or malformed record reads UNREADABLE, never as "nothing happening".
///
/// This opens `control_dir` BY PATH. A caller that holds the restore guard
/// reads through the guard's own held directory instead
/// ([`inspect_intent_at`]), so that the lock and the record it stands for
/// are always in one directory, whatever is renamed over the path between.
pub fn inspect_intent(control_dir: &std::path::Path) -> std::io::Result<RestoreInspection> {
    // An absent control directory is a real None, not an error.
    if !control_dir.exists() {
        return Ok(RestoreInspection::None);
    }
    let rooted = checkpoint_fs::PlatformRootedDir::open(control_dir)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    inspect_intent_at(&rooted)
}

/// [`inspect_intent`] for the store at `store_root`, looked up WITHOUT
/// FOLLOWING ANYTHING below it: [`inspect_intent_no_follow`] of
/// `<store_root>/restore`. A symbolic link (or anything but a directory) at
/// `restore`, or anything but a regular file at the record's name, is an
/// error, never a record read from somewhere else. An absent store,
/// `restore/` or record is [`RestoreInspection::None`]. For a caller that
/// holds no guard; a guard holder reads through the guard's own directory
/// ([`inspect_intent_at`]).
pub fn inspect_intent_in_store(store_root: &std::path::Path) -> std::io::Result<RestoreInspection> {
    inspect_intent_no_follow(&store_root.join("restore"))
}

/// [`inspect_intent`] for the control directory `control_dir`, with its last
/// component looked up WITHOUT FOLLOWING: its parent is opened (the
/// authority, by path), the control directory is opened as a child of that
/// handle, no-follow, asking only for the rights to list, traverse and read
/// (`open_child_root_read`: on Windows never the right to add a file, so a
/// `restore/` whose ACL denies creation can still be read), and the record
/// is read relative to that handle. A link, a file or anything else at the
/// control directory's name is an error; an absent parent, control
/// directory or record is [`RestoreInspection::None`]. The restore previews
/// read the record this way (docs/HAZARDS.md R19).
pub fn inspect_intent_no_follow(
    control_dir: &std::path::Path,
) -> std::io::Result<RestoreInspection> {
    let other = |e: &dyn std::fmt::Display| std::io::Error::other(e.to_string());
    let (Some(parent), Some(name)) = (
        control_dir.parent(),
        control_dir.file_name().and_then(|n| n.to_str()),
    ) else {
        return Err(std::io::Error::other(format!(
            "{} does not name a directory inside another",
            control_dir.display()
        )));
    };
    // A one-component path (`restore`) has an EMPTY parent, which names no
    // directory (`"".exists()` is false): it is the current directory, and
    // a record there must not read as none (PR #26 review 3, item 2).
    let parent = if parent.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        parent
    };
    if !parent.exists() {
        return Ok(RestoreInspection::None);
    }
    let parent_dir = checkpoint_fs::PlatformRootedDir::open(parent).map_err(|e| other(&e))?;
    match parent_dir.metadata(name).map_err(|e| other(&e))? {
        None => return Ok(RestoreInspection::None),
        Some(meta) if meta.kind == checkpoint_fs::EntryKind::Dir => {}
        Some(meta) => {
            return Err(std::io::Error::other(format!(
                "{} is a {}, not a directory; it is not followed",
                control_dir.display(),
                meta.kind.describe()
            )))
        }
    }
    let control = parent_dir
        .open_child_root_read(name)
        .map_err(|e| other(&e))?;
    read_record(&control, RESTORE_INTENT_FILE)
}

/// [`inspect_intent`] through an already held control directory: the record
/// is read relative to `control` (no-follow at the name), never by a path
/// that could now lead somewhere else.
pub fn inspect_intent_at(
    control: &checkpoint_fs::PlatformRootedDir,
) -> std::io::Result<RestoreInspection> {
    read_record(control, RESTORE_INTENT_FILE)
}

fn read_record(
    dir: &checkpoint_fs::PlatformRootedDir,
    rel: &str,
) -> std::io::Result<RestoreInspection> {
    let policy = checkpoint_fs::budget::BudgetPolicy::from_env()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    read_record_with_policy(dir, rel, &policy)
}

fn read_record_with_policy(
    dir: &checkpoint_fs::PlatformRootedDir,
    rel: &str,
    policy: &checkpoint_fs::budget::BudgetPolicy,
) -> std::io::Result<RestoreInspection> {
    let budget = policy.apply(checkpoint_fs::budget::ByteBudget::RESTORE_INTENT);
    match dir.read_file_bounded(rel, budget) {
        Ok(None) => Ok(RestoreInspection::None),
        Ok(Some(bytes)) => {
            // STRICT DECODING: from_utf8_lossy turns corrupt
            // bytes into U+FFFD, which can survive parsing and structural
            // validation — corrupted root IDs, rescue refs, or timestamps
            // must never read as valid evidence.
            let text = match String::from_utf8(bytes) {
                Ok(t) => t,
                Err(e) => {
                    return Ok(RestoreInspection::Unreadable {
                        reason: format!("intent bytes are not valid UTF-8: {e}"),
                    })
                }
            };
            match checkpoint_format::parse_json(&text) {
                Err(e) => Ok(RestoreInspection::Unreadable {
                    reason: format!("malformed JSON: {e}"),
                }),
                Ok(v) => Ok(match RestoreIntent::try_from(&v) {
                    Ok(intent) if intent.phase == RestorePhase::Complete => {
                        RestoreInspection::Complete(Box::new(intent))
                    }
                    Ok(intent) => RestoreInspection::Incomplete(Box::new(intent)),
                    Err(reason) => RestoreInspection::Unreadable { reason },
                }),
            }
        }
        Err(e) if e.code == "fs/budget-exceeded" => {
            let hint = checkpoint_fs::budget::override_hint(budget.role);
            Ok(RestoreInspection::Unreadable {
                reason: format!("{e}; {hint}"),
            })
        }
        Err(e) => Err(std::io::Error::other(e.to_string())),
    }
}

/// Two-space JSON rendering — the JSON.stringify(value, null, 2) shape,
/// INCLUDING the empty cases: {} and [] render INLINE, never as blank
/// interior lines (byte-parity correction).
fn render_two_space(value: &JsonValue, indent: usize) -> String {
    use checkpoint_format::JsonValue;
    let pad = "  ".repeat(indent);
    let inner = "  ".repeat(indent + 1);
    match value {
        JsonValue::Object(o) if o.is_empty() => "{}".to_string(),
        JsonValue::Array(a) if a.is_empty() => "[]".to_string(),
        JsonValue::Object(o) => {
            let rows: Vec<String> = o
                .iter()
                .map(|(k, v)| {
                    let key =
                        checkpoint_format::stringify_json(&JsonValue::from(k.to_string())).unwrap();
                    format!("{inner}{key}: {}", render_two_space(v, indent + 1))
                })
                .collect();
            format!("{{\n{}\n{pad}}}", rows.join(",\n"))
        }
        JsonValue::Array(a) => {
            let rows: Vec<String> = a
                .iter()
                .map(|v| format!("{inner}{}", render_two_space(v, indent + 1)))
                .collect();
            format!("[\n{}\n{pad}]", rows.join(",\n"))
        }
        other => checkpoint_format::stringify_json(other).unwrap_or_else(|_| "null".to_string()),
    }
}

mod advice;
mod scope;
pub use advice::{
    interrupted_restore_advice, interrupted_restore_advice_for_history, release_record_by_hand,
    unreadable_intent_advice, BlockedAdvice, Resolution,
};

#[cfg(test)]
mod tests;
