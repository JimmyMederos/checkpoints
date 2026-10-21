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
/// is saved, and the manual steps that work TODAY. One place, so the restore
/// verbs and `ckpt save` say the same true thing.
///
/// SEAM(resume-design): `ckpt` has no resume or abandon verb yet (the
/// executor can resume a recorded restore, but no CLI path passes it the plan;
/// `ExecuteArgs { resume: false }` is hardcoded in `checkpoint-cli` and
/// `checkpoint-verbs`). Until that design is decided this text names the
/// manual steps and says plainly that no verb does it. When a verb exists,
/// this is the one function to change, and `docs/HAZARDS.md` W4 to close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedAdvice {
    /// What happened and what is blocked, in full sentences.
    pub what: String,
    /// The manual steps, numbered, that work today.
    pub recover: String,
}

/// `\\?\C:\x` is how the backend spells a path; the person typed `C:\x`.
fn display_root(root: &str) -> &str {
    root.strip_prefix(r"\\?\").unwrap_or(root)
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
            "It was part way through: some files in that directory are now the checkpoint's and \
             some are still the earlier ones"
        }
    };
    let what = format!(
        "an earlier restore into {root} stopped at phase \"{}\" and was never completed (started \
         {}; it meant to write {} file(s) and delete {}). {progress}. {rescue_sentence}. Until \
         this is resolved it blocks every restore from this store (load, take, restore-files), \
         into any directory, and `ckpt save`, which would record a half-switched tree on your \
         current head. If no other ckpt restore is running, it was interrupted; a restore that \
         is running now cannot be told apart from one that stopped",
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
    let recover = format!(
        "ckpt has no verb that resumes or abandons an interrupted restore yet, so by hand: \
         (1) find out why it stopped (that run's refusal named the file; on Windows a read-only \
         attribute is cleared with `attrib -R <file>`, and a file another program holds open \
         needs that program closed; on Linux a file or directory this user cannot write) and \
         fix it; \
         (2) look at the tree; \
         (3) delete {} (it only records the interruption; saved heads are not touched); \
         (4) {go_on}. Do not run `ckpt save` before step 3",
        intent_file.display()
    );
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
