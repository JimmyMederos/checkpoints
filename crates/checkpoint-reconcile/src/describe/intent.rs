//! Durable restore-intent state, exact serialization, and inspection.

use checkpoint_format::JsonValue;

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
    /// `take` only: the normalized, root-relative selectors the take was
    /// scoped to. `None` for a whole-tree restore. `--abort` of a scoped
    /// restore touches only these paths.
    pub scope: Option<Vec<String>>,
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
            Some(JsonValue::Null) => None,
            Some(JsonValue::Array(rows)) => Some(
                rows.iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| "intent.lineage.scope holds a non-string".to_string())
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            _ => return Err("intent.lineage.scope missing or not an array".to_string()),
        };
        if (verb == VERB_TAKE) != scope.is_some() {
            return Err("intent.lineage.scope disagrees with the verb".to_string());
        }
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

/// Record an intent phase durably (control dir created recursively; two-
/// space JSON + trailing newline). REFUSES to write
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
    std::fs::create_dir_all(control_dir).map_err(|e| {
        fmt_refusal(
            "restore/intent-record-failed",
            e.to_string(),
            checkpoint_format::JsonObject::new(),
        )
    })?;
    let rooted = checkpoint_fs::PlatformRootedDir::open(control_dir).map_err(|e| {
        fmt_refusal(
            "restore/intent-record-failed",
            e.to_string(),
            checkpoint_format::JsonObject::new(),
        )
    })?;
    let rendered = intent.to_json()?;
    let text = format!("{}\n", render_two_space(&rendered, 0));
    use checkpoint_fs::PublishOptions;
    rooted
        .durable_write(
            RESTORE_INTENT_FILE,
            text.as_bytes(),
            PublishOptions::DURABLE,
        )
        .map(|_| ())
        .map_err(|e| {
            fmt_refusal(
                "restore/intent-record-failed",
                e.to_string(),
                checkpoint_format::JsonObject::new(),
            )
        })
}

/// Inspect the control directory's intent state. ENOENT reads as none; a
/// torn or malformed record reads UNREADABLE, never as "nothing happening".
pub fn inspect_intent(control_dir: &std::path::Path) -> std::io::Result<RestoreInspection> {
    // An absent control directory is a real None, not an error.
    if !control_dir.exists() {
        return Ok(RestoreInspection::None);
    }
    let rooted = checkpoint_fs::PlatformRootedDir::open(control_dir)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    match rooted.read_file_bounded(
        RESTORE_INTENT_FILE,
        checkpoint_fs::budget::ByteBudget::RESTORE_INTENT,
    ) {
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

// ---------------------------------------------------------------------------
// What a person is told when an interrupted restore blocks the store.
// ---------------------------------------------------------------------------

/// The text a refusal carries when a restore intent is on disk that was never
/// completed (or cannot be read): what is half done, where the tree as it was
/// is saved, and how to resolve it. One place, so the restore verbs, `ckpt
/// save` and the other guarded verbs say the same true thing.
///
/// A record that carries its [`Lineage`] is resolved by the verb that wrote it:
/// `ckpt <verb> --continue` or `ckpt <verb> --abort`. A record without one
/// (written by the original JavaScript engine, or a caller that did not say
/// what the restore was for) cannot be continued or aborted, because nothing
/// would say where to; those get the steps by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedAdvice {
    /// What happened and what is blocked, in full sentences.
    pub what: String,
    /// The steps to take, numbered.
    pub recover: String,
}

/// `\\?\C:\x` is how the backend spells a path; the person typed `C:\x`.
fn display_root(root: &str) -> &str {
    root.strip_prefix(r"\\?\").unwrap_or(root)
}

/// THE WAY OUT BY HAND, for a record that `--continue` and `--abort` cannot act
/// on (the directory it was into was moved, deleted or created again; the
/// store lost what they need; the record has no lineage). It is a step the
/// person takes, never one ckpt takes for them: move the record aside, keep
/// it, with the exact path, and the heads that hold what (so nothing is lost
/// by doing so). Every refusal that can strand a record says this, in these
/// words, so there is one procedure to learn and to document.
pub fn release_record_by_hand(prior: &RestoreIntent, control_dir: &std::path::Path) -> String {
    let intent_file = control_dir.join(RESTORE_INTENT_FILE);
    let kept = control_dir.join(format!("{RESTORE_INTENT_FILE}.kept"));
    let mut heads: Vec<String> = Vec::new();
    if prior.rescue_ref == crate::NOTHING_TO_RESCUE {
        heads.push(
            "the directory held nothing when the restore began, so no head holds its \
             starting state"
                .to_string(),
        );
    } else {
        heads.push(format!(
            "{} holds the tree as it was before the restore began",
            head_words(prior.rescue_head.as_deref(), &prior.rescue_ref)
        ));
    }
    if let Some(lineage) = &prior.lineage {
        for (index, note) in lineage.later_rescues.iter().enumerate() {
            heads.push(format!(
                "{} holds the tree as it was when pass {} of `--continue`/`--abort` began \
                 (edits made since the stop included)",
                head_words(note.rescue_head.as_deref(), &note.rescue_ref),
                index + 2
            ));
        }
        heads.push(format!(
            "the restore was moving to {}",
            target_words(&lineage.target)
        ));
    }
    // The command that makes the tree consistent again, spelled out. The
    // directory is, by the time anyone reads this, not where the restore began
    // (that is why the way out is by hand), so the by-hand restore needs
    // `--accept-different-root` as well as `--confirm-unusual`.
    let began_in = display_root(&prior.root);
    let consistent = if prior.rescue_ref == crate::NOTHING_TO_RESCUE {
        match &prior.lineage {
            // The full id, never what the person typed: that may have been
            // nothing (the default head), and a head may have moved since.
            Some(lineage) => format!(
                "the directory held nothing before the restore began, so there is no earlier \
                 tree to go back to; to finish the restore instead:\n\
                 \x20      ckpt restore-files {} --root \"<where the directory is now>\" --yes \
                 --confirm-unusual --accept-different-root",
                lineage.target.target_id
            ),
            None => "the directory held nothing before the restore began, so there is no earlier \
                     tree to go back to; empty it, or run the restore again"
                .to_string(),
        }
    } else {
        let back = prior
            .rescue_head
            .as_deref()
            .filter(|h| !h.is_empty())
            .unwrap_or(&prior.rescue_ref);
        format!(
            "this puts the tree back as it was before the restore began \
             (--accept-different-root: it began in {began_in}):\n\
             \x20      ckpt restore-files \"{back}\" --root \"<where the directory is now>\" --yes \
             --confirm-unusual --accept-different-root"
        )
    };
    format!(
        "By hand, nothing is deleted:\n\
         \x20 1. rename {}\n\
         \x20    to {} (move it aside and keep it). That clears the block.\n\
         \x20 2. BEWARE: the directory may be HALF RESTORED, and once the record is aside nothing \
         stops `ckpt save` from recording that mixture. Make it consistent FIRST; {consistent}\n\
         \x20 What is saved: {}.",
        intent_file.display(),
        kept.display(),
        heads.join("; ")
    )
}

/// The checkpoint a restore was moving to, as a person reads it: the name they
/// typed when there was one, and the id.
fn target_words(target: &RestoreTarget) -> String {
    let short: String = target.target_id.chars().take(8).collect();
    let named = if target.target_ref.is_empty() {
        target.target_head.as_deref().unwrap_or("")
    } else {
        target.target_ref.as_str()
    };
    if named.is_empty() || named == target.target_id {
        format!("checkpoint {short}")
    } else {
        format!("\"{named}\" (checkpoint {short})")
    }
}

fn head_words(head: Option<&str>, checkpoint: &str) -> String {
    match head {
        Some(head) if !head.is_empty() => format!("head \"{head}\" (checkpoint {checkpoint})"),
        _ => format!("checkpoint {checkpoint} (no head names it)"),
    }
}

/// Advice for a readable intent that never reached `complete`. `control_dir`
/// is the store's `restore` directory (where `restore-intent.json` lives).
pub fn interrupted_restore_advice(
    prior: &RestoreIntent,
    control_dir: &std::path::Path,
) -> BlockedAdvice {
    let root = display_root(&prior.root);
    let intent_file = control_dir.join(RESTORE_INTENT_FILE);
    let nothing_saved = prior.rescue_ref == crate::NOTHING_TO_RESCUE;
    let rescue_sentence = if nothing_saved {
        "That directory held nothing to rescue when the restore began, so there is no rescue \
         head to go back to"
            .to_string()
    } else {
        match &prior.rescue_head {
            Some(head) if !head.is_empty() => format!(
                "The tree as it was before that restore began is saved on head \"{head}\" \
                 (checkpoint {})",
                prior.rescue_ref
            ),
            _ => format!(
                "The tree as it was before that restore began is saved as checkpoint {}",
                prior.rescue_ref
            ),
        }
    };
    let progress = match prior.phase {
        RestorePhase::Rescued => "It had saved the tree and not yet changed any file in it",
        _ => {
            "It was part way through: some files there are now the checkpoint's, some are still \
              the earlier ones"
        }
    };
    let verb = prior
        .lineage
        .as_ref()
        .map_or("restore", |lineage| lineage.target.verb.as_str());
    // Short lines, most important first (HAZARDS H135: this was one line of
    // some 400 words). Only that directory is frozen for saving: a save of
    // another directory, beside it, runs.
    let what = format!(
        "an earlier {verb} into {root} was interrupted (phase \"{}\", started {}; it meant to \
         write {} file(s) and delete {}).\n\
         {progress}. {rescue_sentence}.\n\
         Until it is resolved it blocks every restore from this store, a save of that \
         directory (or of one inside or around it), and fork, overwrite, delete, undo and redo. \
         A running restore holds the restore guard and is refused as running; this one is not \
         running",
        prior.phase.as_str(),
        prior.started_at,
        prior.planned_writes.len(),
        prior.planned_deletes.len(),
    );
    let go_on = if nothing_saved {
        "run the restore again".to_string()
    } else {
        match &prior.rescue_head {
            Some(head) if !head.is_empty() => format!(
                "run the restore again (it first saves the tree as it is now on a new rescue \
                 head), or put the tree back as it was before with `ckpt load {head} --yes` \
                 (add --confirm-unusual if it asks)"
            ),
            _ => "run the restore again (it first saves the tree as it is now on a new \
                  rescue head)"
                .to_string(),
        }
    };
    const CAUSES: &str = "(that run's refusal named the file; on Windows a read-only attribute is \
                          cleared with `attrib -R <file>`, and a file another program holds open \
                          needs that program closed; on Linux a file or directory this user \
                          cannot write)";
    let recover = match &prior.lineage {
        Some(lineage) => {
            let scope_words = match &lineage.target.scope {
                Some(paths) => format!("the {} path(s) it was taking", paths.len()),
                None => "the tree".to_string(),
            };
            let back = if nothing_saved {
                format!(
                    "takes {scope_words} back to empty (the directory held nothing when the \
                     restore began; what the restore wrote is saved on a new rescue head, then \
                     removed)"
                )
            } else {
                format!(
                    "puts {scope_words} back as it was before the restore began (checkpoint {})",
                    prior.rescue_ref
                )
            };
            format!(
                "\n  finish it: `ckpt {verb} --continue --dry-run` shows what moving to {} would \
                 do now; `ckpt {verb} --continue --yes` does it.\n\
                 \x20 undo it:   `ckpt {verb} --abort --dry-run`, then `ckpt {verb} --abort --yes`, \
                 {back}.\n\
                 \x20 Either plans again from the files as they are now and first saves what it \
                 would replace or delete on a new rescue head, so edits made since the stop are \
                 kept; add --confirm-unusual (and --accept-different-root, if the first run \
                 needed it) when it asks. If it stops again, run either again.\n\
                 \x20 If it stopped on a file it could not change {CAUSES}, fix that first. Do \
                 not run `ckpt save` there until one has finished.\n\
                 \x20 If the directory is gone or was moved, neither can act. {}",
                target_words(&lineage.target),
                release_record_by_hand(prior, control_dir),
            )
        }
        None => format!(
            "this record was written without the facts `--continue` and `--abort` need (which \
             checkpoint it was moving to), so they cannot act on it; by hand:\n\
             \x20 (1) find out why it stopped {CAUSES} and fix it;\n\
             \x20 (2) look at the tree;\n\
             \x20 (3) move {} aside (rename it, keep it: it only records the interruption; saved \
             heads are not touched). {};\n\
             \x20 (4) {go_on}. Do not run `ckpt save` before step 3",
            intent_file.display(),
            release_record_by_hand(prior, control_dir),
        ),
    };
    BlockedAdvice { what, recover }
}

/// Advice for an intent file that exists but cannot be read: it may be the
/// only record of an interrupted restore, so nothing proceeds over it.
pub fn unreadable_intent_advice(reason: &str, control_dir: &std::path::Path) -> BlockedAdvice {
    let intent_file = control_dir.join(RESTORE_INTENT_FILE);
    BlockedAdvice {
        what: format!(
            "the restore record {} exists but cannot be read ({reason}). It may be the only \
             record of a restore that was interrupted, so every restore from this store (load, \
             take, restore-files) and `ckpt save` refuse until it is looked at",
            intent_file.display()
        ),
        recover: format!(
            "by hand: (1) `ckpt heads --all` lists any pre-restore-* head, which holds the tree \
             as it was before a restore; (2) look at the tree; (3) move {} aside (rename it, \
             keep it); (4) run the restore again, or `ckpt load <pre-restore head> --yes` to \
             put the tree back",
            intent_file.display()
        ),
    }
}

#[cfg(test)]
mod by_hand_advice_tests {
    use super::*;

    fn intent(rescue_ref: &str, rescue_head: Option<&str>) -> RestoreIntent {
        RestoreIntent {
            phase: RestorePhase::Writing,
            root: r"\\?\/data/work".to_string(),
            root_id: "root-id".to_string(),
            rescue_ref: rescue_ref.to_string(),
            rescue_head: rescue_head.map(str::to_string),
            announced: AnnouncedTotals {
                count: 0,
                total_bytes: 0,
                overwrite_count: 0,
                overwrite_bytes: 0,
            },
            confirmed_unusual: false,
            unusual_reasons: Vec::new(),
            planned_deletes: Vec::new(),
            planned_writes: Vec::new(),
            plan_digest: None,
            started_at: "2026-10-22T00:00:00.000Z".to_string(),
            finished_at: None,
            lineage: Some(Lineage {
                target: RestoreTarget {
                    verb: VERB_LOAD.to_string(),
                    target_id: "1".repeat(64),
                    target_head: Some("main".to_string()),
                    target_ref: "main".to_string(),
                    scope: None,
                },
                rescue_id: None,
                later_rescues: Vec::new(),
                attempt: 1,
                durability_unconfirmed: false,
            }),
        }
    }

    /// PR #4 review 2, item 4: the by-hand restore of a moved root needs
    /// `--accept-different-root`, and a tree whose record is moved aside may be
    /// half restored, which `ckpt save` would record.
    #[test]
    fn the_way_out_gives_a_command_that_works_for_a_moved_root_and_warns_of_a_half_tree() {
        let control = std::path::Path::new("/store/restore");
        let said = release_record_by_hand(
            &intent("pre-load-1022@abcd1234", Some("pre-load-1022")),
            control,
        );
        assert!(
            said.contains(
                "ckpt restore-files \"pre-load-1022\" --root \"<where the directory is now>\" \
                 --yes --confirm-unusual --accept-different-root"
            ),
            "{said}"
        );
        assert!(said.contains("HALF RESTORED"), "{said}");
        assert!(said.contains("`ckpt save`"), "{said}");
        assert!(said.contains("Make it consistent FIRST"), "{said}");
        // It says where the restore began, without the verbatim-path prefix.
        assert!(said.contains("it began in /data/work"), "{said}");
        assert!(!said.contains(r"\?\"), "{said}");

        // No head names the rescue: the reference itself.
        let said = release_record_by_hand(&intent("abcd1234", None), control);
        assert!(said.contains("restore-files \"abcd1234\" --root"), "{said}");
    }

    /// A directory that held nothing has no earlier tree: the command finishes
    /// the restore instead, still with the flag for a moved root.
    #[test]
    fn the_way_out_of_a_restore_into_an_empty_directory_finishes_it_instead() {
        let control = std::path::Path::new("/store/restore");
        let said = release_record_by_hand(&intent(crate::NOTHING_TO_RESCUE, None), control);
        assert!(
            said.contains("held nothing before the restore began"),
            "{said}"
        );
        // The full id of the target, never what was typed (H135: with no ref
        // typed this spelled `ckpt restore-files ""`).
        let id = "1".repeat(64);
        assert!(
            said.contains(&format!(
                "ckpt restore-files {id} --root \"<where the directory is now>\" --yes \
                 --confirm-unusual --accept-different-root"
            )),
            "{said}"
        );
        assert!(said.contains("HALF RESTORED"), "{said}");
        let mut typed_nothing = intent(crate::NOTHING_TO_RESCUE, None);
        if let Some(lineage) = typed_nothing.lineage.as_mut() {
            lineage.target.target_ref = String::new();
            lineage.target.target_head = None;
        }
        let said = release_record_by_hand(&typed_nothing, control);
        assert!(!said.contains("\"\""), "an empty ref: {said}");
        assert!(said.contains("moving to checkpoint 11111111"), "{said}");
        let advice = interrupted_restore_advice(&typed_nothing, control);
        assert!(!advice.recover.contains("\"\""), "{}", advice.recover);
        assert!(
            advice.recover.contains("ckpt load --continue"),
            "{}",
            advice.recover
        );

        let mut bare = intent(crate::NOTHING_TO_RESCUE, None);
        bare.lineage = None;
        let said = release_record_by_hand(&bare, control);
        assert!(
            said.contains("empty it, or run the restore again"),
            "{said}"
        );
    }
}
