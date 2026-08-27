//! Wave 1 describe surfaces: measured delete/write description, emptied-
//! directory derivation, and the durable restore-intent state machine.
//!
//! EVIDENCE LAW (exit-review finding 3): describe APIs take the AUTHORITY
//! plus RELATIVE plan/manifest entries and perform their own handle-
//! relative observations. Callers cannot hand us pre-measured facts.

use checkpoint_format::JsonValue;

use std::collections::BTreeSet;
use std::path::PathBuf;

use super::announce::{
    Announcement, BlockedWrite, ClassifiedWrite, DeleteRow, ManifestEntry, OverwriteRow,
    RefusalKind, RefusedWrite, WriteClass,
};
use super::resolve::{resolve_for_unlink, UnlinkResolution};

/// Walk RELATIVE plan paths into a measured announcement. Each path is
/// resolved immediately-before-description through the owned handle. Non-ok
/// rows are TYPED FIELDS on the announcement — gone/escaped/protected/
/// directory each render in their own voice; nothing hides in a generic
/// blocked tuple vector (re-review correction). Orphan staging is filtered
/// from the RESOLVED targets exactly as the oracle does.
pub fn describe_delete_set(
    authority: &crate::LiveTreeAuthority,
    root: &str,
    rel_paths: &[String],
    store_root_real: Option<&std::path::Path>,
    floor_paths: &[PathBuf],
) -> Announcement {
    let mut announcement = Announcement {
        root: root.to_string(),
        ..Announcement::default()
    };
    for path in rel_paths {
        match resolve_for_unlink(authority, path, store_root_real, floor_paths) {
            UnlinkResolution::Ok {
                size,
                is_link,
                resolved,
                ..
            } => {
                if super::announce::is_orphan_staging(path) {
                    announcement.orphan_staging.push(path.clone());
                }
                announcement.deletes.push(DeleteRow {
                    path: path.clone(),
                    resolved,
                    size,
                    is_link,
                });
            }
            UnlinkResolution::Gone => announcement.gone_deletes.push(path.clone()),
            UnlinkResolution::Escaped { resolved } => {
                announcement.escaped_deletes.push((path.clone(), resolved))
            }
            UnlinkResolution::Protected { resolved, boundary } => announcement
                .boundary_escaped_deletes
                .push((path.clone(), boundary, resolved)),
            UnlinkResolution::Directory { .. } => {
                announcement.directory_collisions.push(path.clone())
            }
            // NO SILENT DROPS (re-review #3): an unmeasurable target is a
            // named typed row; the ceremony never loses a delete target.
            UnlinkResolution::CannotTell { error } => {
                announcement.cannot_tell_deletes.push((path.clone(), error))
            }
        }
    }
    announcement
}

/// Write-side description output: every manifest entry classified
/// INDEPENDENTLY (re-review correction): one unreadable/raced/vanished
/// target can never abort the description of the others.
#[derive(Debug, Clone, Default)]
pub struct WriteDescription {
    pub overwrites: Vec<OverwriteRow>,
    pub classified: Vec<ClassifiedWrite>,
    pub creates: Vec<String>,
    pub relinks: Vec<String>,
    pub verified_count: usize,
    pub blocked_writes: Vec<BlockedWrite>,
    pub write_refused: Vec<RefusedWrite>,
    /// Plan-known boundary facts carried through verbatim.
    pub protected_by_boundary: Vec<(String, String)>,
    pub inert_by_boundary: Vec<(String, String)>,
}

impl WriteDescription {
    /// COMPOSITION LAW (re-review correction): fields existing independently
    /// is not evidence the user sees them — this transfers every write-side
    /// measurement into the announcement the renderer speaks.
    pub fn apply_to(&self, announcement: &mut Announcement) {
        announcement.creates = self.creates.clone();
        announcement.relinks = self.relinks.clone();
        announcement.verified_count = self.verified_count;
        announcement
            .overwrites
            .extend(self.overwrites.iter().cloned());
        announcement
            .blocked_writes
            .extend(self.blocked_writes.iter().cloned());
        announcement
            .write_refused
            .extend(self.write_refused.iter().cloned());
        announcement.protected_by_boundary = self.protected_by_boundary.clone();
        announcement.inert_by_boundary = self.inert_by_boundary.clone();
    }
}

/// Emptied dirs (deepest-first) and kept dirs with remaining-child counts.
pub type EmptiedReport = (Vec<String>, Vec<(String, usize)>);

/// COMPOSITION LAW twin for the husk derivation.
pub fn apply_emptied_report(report: &EmptiedReport, announcement: &mut Announcement) {
    announcement.emptied_dirs = report.0.clone();
    announcement.kept_dirs = report.1.clone();
}

/// Classify each manifest entry against the REAL destination through the
/// owned handle. KEYED ON THE MANIFEST KIND (re-review correction):
/// manifest link -> Relink unconditionally; destination link under a file
/// entry -> Divergent overwrite of that link; Verified requires digest AND
/// size match; everything else divergent with bytes_at_risk = REAL length.
pub fn describe_write_set(
    authority: &crate::LiveTreeAuthority,
    entries: &[ManifestEntry],
    store_root_real: Option<&std::path::Path>,
    floor_paths: &[PathBuf],
    plan_protected_by_boundary: &[(String, String)],
    plan_inert_by_boundary: &[(String, String)],
) -> std::io::Result<WriteDescription> {
    use checkpoint_fs::backend::EntryKind;
    let rooted = authority.rooted();
    let root_real = authority.root_real();
    // BOUNDARY CONTEXT (re-review #3): plan-known rows are PLAN FACTS,
    // carried verbatim and rendered as their own skipped lines; runtime
    // boundary hits below become structural write refusals. A manifest
    // entry behind a boundary is never classified as a write.
    let mut out = WriteDescription {
        protected_by_boundary: plan_protected_by_boundary.to_vec(),
        inert_by_boundary: plan_inert_by_boundary.to_vec(),
        ..WriteDescription::default()
    };

    for entry in entries {
        let path = entry.path().to_string();
        if plan_inert_by_boundary.iter().any(|(p, _)| p == &path)
            || plan_protected_by_boundary.iter().any(|(p, _)| p == &path)
        {
            continue;
        }
        let display = root_real.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Some(boundary) =
            super::resolve::boundary_for(&display, root_real, store_root_real, floor_paths)
        {
            out.write_refused.push(RefusedWrite {
                path: path.clone(),
                kind: RefusalKind::Boundary {
                    boundary,
                    resolved: display,
                },
            });
            continue;
        }
        match rooted.metadata(&path) {
            // Nothing on disk. A create destroys nothing and is SAID so.
            Ok(None) => {
                out.creates.push(path.clone());
                out.classified.push(ClassifiedWrite {
                    path: path.clone(),
                    class: WriteClass::FreshCreate,
                    bytes_at_risk: 0,
                    new_size: match entry {
                        ManifestEntry::File { size, .. } => Some(*size),
                        ManifestEntry::Link { .. } => None,
                    },
                    is_link: entry.is_link(),
                });
            }
            // The atomic-write law refuses rather than removing a tree.
            Ok(Some(meta)) if meta.kind == EntryKind::Dir => {
                out.blocked_writes.push(BlockedWrite {
                    path: path.clone(),
                    resolved: display,
                });
            }
            Ok(Some(meta)) => {
                // THE EXECUTOR REWRITES EVERY LINK UNCONDITIONALLY, so the
                // MANIFEST kind decides relink — never the destination's
                // current shape.
                if let ManifestEntry::Link { target, .. } = entry {
                    out.relinks.push(path.clone());
                    out.classified.push(ClassifiedWrite {
                        path: path.clone(),
                        class: WriteClass::Relink,
                        bytes_at_risk: 0,
                        new_size: None,
                        is_link: true,
                    });
                    let _ = target; // target compared at execution, Wave 2
                    continue;
                }
                let digest = match entry {
                    ManifestEntry::File { digest, size, .. } => (digest, *size),
                    ManifestEntry::Link { .. } => unreachable!(),
                };
                let dest_is_link = meta.kind == EntryKind::Symlink;
                // UNKNOWN IS NEVER "SAME" for CONTENT: an unreadable or
                // over-budget REGULAR file classifies DIVERGENT — it will
                // be written — and the failure is NAMED in its own row.
                // STRUCTURAL loss refuses instead (see measure_content).
                let measurement = if dest_is_link {
                    Ok(false)
                } else {
                    measure_content(rooted, &path, digest.0)
                };
                match measurement {
                    Ok(matches) if matches && meta.len == digest.1 && !dest_is_link => {
                        out.verified_count += 1;
                        out.classified.push(ClassifiedWrite {
                            path: path.clone(),
                            class: WriteClass::Verified,
                            bytes_at_risk: meta.len,
                            new_size: Some(digest.1),
                            is_link: false,
                        });
                    }
                    Ok(_) => {
                        // A link standing where a file belongs loses the
                        // link (its lstat length), never its target's bytes.
                        out.overwrites.push(OverwriteRow {
                            path: path.clone(),
                            bytes_at_risk: meta.len,
                            new_size: Some(digest.1),
                            is_link: dest_is_link,
                        });
                        out.classified.push(ClassifiedWrite {
                            path: path.clone(),
                            class: WriteClass::Divergent,
                            bytes_at_risk: meta.len,
                            new_size: Some(digest.1),
                            is_link: dest_is_link,
                        });
                    }
                    Err(MeasurementFailure::Content(err)) => {
                        out.overwrites.push(OverwriteRow {
                            path: path.clone(),
                            bytes_at_risk: meta.len,
                            new_size: Some(digest.1),
                            is_link: false,
                        });
                        out.classified.push(ClassifiedWrite {
                            path: path.clone(),
                            class: WriteClass::Divergent,
                            bytes_at_risk: meta.len,
                            new_size: Some(digest.1),
                            is_link: false,
                        });
                        out.write_refused.push(RefusedWrite {
                            path: path.clone(),
                            kind: RefusalKind::ContentUnmeasurableButWritable(err),
                        });
                    }
                    // RACE LAW (re-review #4): a structural loss between
                    // lstat and open REFUSES — no overwrite row, no promise
                    // that it "will be written".
                    Err(MeasurementFailure::Structural(err)) => {
                        out.write_refused.push(RefusedWrite {
                            path: path.clone(),
                            kind: RefusalKind::StructuralRefusal(err),
                        });
                    }
                    // VANISHED (re-review #5): confirmed gone by
                    // re-observation. Nothing is at risk and nothing will
                    // be overwritten — the entry is a plain create, exactly
                    // the frozen verdict.state === "gone" branch.
                    Err(MeasurementFailure::Vanished) => {
                        out.creates.push(path.clone());
                        out.classified.push(ClassifiedWrite {
                            path: path.clone(),
                            class: WriteClass::FreshCreate,
                            bytes_at_risk: 0,
                            new_size: Some(digest.1),
                            is_link: false,
                        });
                    }
                }
            }
            Err(e) => {
                // STRUCTURAL REFUSAL (re-review #3): handle-walk refusals
                // mean rooted execution will NOT write here — symlinked
                // parent, invalid path, forbidden identity, type mismatch.
                // Never an overwrite, never "treated as CHANGED".
                out.write_refused.push(RefusedWrite {
                    path: path.clone(),
                    kind: RefusalKind::StructuralRefusal(e),
                });
            }
        }
    }
    Ok(out)
}

/// EMPTIED-DIRECTORY DERIVATION, faithful to describeEmptiedDirectories
/// (files-restore.mjs:567): candidates are ALL proper ancestors of ALL
/// doomed paths collected UP FRONT (single pass, deepest-first) — the old
/// per-parent walk could record `p` kept via one sibling then emptied via
/// another. A directory holding any manifest entry SURVIVES: the write
/// pass repopulates it, so it is never a husk. Every question is asked of
/// the handle; an unreadable or refused directory is never removed.
pub fn derive_emptied_directories(
    authority: &crate::LiveTreeAuthority,
    doomed: &[String],
    manifest_entries: &[ManifestEntry],
) -> std::io::Result<EmptiedReport> {
    use checkpoint_fs::backend::EntryKind;
    let rooted = authority.rooted();

    let survives = |dir: &str| {
        let prefix = format!("{dir}/");
        manifest_entries
            .iter()
            .any(|e| e.path().starts_with(&prefix))
    };

    // Every PROPER ancestor of a doomed path, deepest first.
    let mut candidates: Vec<String> = Vec::new();
    for target in doomed {
        let mut dir = target.rsplit_once('/').map(|(p, _)| p.to_string());
        while let Some(d) = dir {
            dir = d.rsplit_once('/').map(|(p, _)| p.to_string());
            if !candidates.contains(&d) {
                candidates.push(d);
            }
        }
    }
    candidates.sort_by(|a, b| {
        b.split('/')
            .count()
            .cmp(&a.split('/').count())
            .then(a.cmp(b))
    });

    let mut emptied: BTreeSet<String> = BTreeSet::new();
    let mut kept: Vec<(String, usize)> = Vec::new();
    for dir in candidates {
        if survives(&dir) {
            continue;
        }
        // Fail-safe-by-design (re-review #3): absent/unreadable/refused ->
        // NOT removed, per directory. One bad husk never aborts the report.
        let children = match rooted.read_dir(&dir) {
            Ok(Some(c)) => c,
            Ok(None) | Err(_) => continue,
        };
        let left_behind = children
            .iter()
            .filter(|c| {
                let rel = format!("{dir}/{}", c.name.to_string_lossy());
                if c.kind == EntryKind::Dir {
                    !emptied.contains(&rel)
                } else {
                    !doomed.contains(&rel)
                }
            })
            .count();
        if left_behind == 0 {
            emptied.insert(dir);
        } else if !kept.iter().any(|(p, _)| p == &dir) {
            kept.push((dir, left_behind));
        }
    }
    // Deepest-first output order (the order removal must run in).
    let mut emptied: Vec<String> = emptied.into_iter().collect();
    emptied.sort_by(|a, b| {
        b.split('/')
            .count()
            .cmp(&a.split('/').count())
            .then(a.cmp(b))
    });
    Ok((emptied, kept))
}

// ---------------------------------------------------------------------------
// THE DURABLE RESTORE INTENT — the FULL frozen contract (files-restore.mjs:
// 971-993). These fields bind a resume to the prior rescue, plan,
// consequence, and consent; omitting any of them breaks crash-detectability.
// ---------------------------------------------------------------------------

pub const RESTORE_INTENT_FILE: &str = "restore-intent.json";
pub const RECORD_TYPE: &str = "checkpoint-restore-intent";

/// Frozen durable phases START AT rescued: there is no "planned" intent on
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
    /// STRENGTHENING over the frozen record (Wave-2 review): binds the
    /// durable evidence to the exact plan identity. Absent on intents
    /// minted by the frozen JS (optional on read; always written here).
    pub plan_digest: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

impl RestoreIntent {
    /// Key order matches the frozen object literal EXACTLY — byte parity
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
        // STRICT EVIDENCE (re-review #3): a syntactically valid record with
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
            // Optional on read for frozen-JS interop; the Rust writer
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

/// Structural consistency of phase and timestamps (re-review #4):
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

/// THE SEMANTIC INSPECTION (re-review #2 correction): callers must NOT have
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
    /// the frozen JS (re-review #3, deliberate divergence): an UNREADABLE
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
/// space JSON + trailing newline per JS parity). REFUSES to write
/// internally inconsistent evidence (re-review #4): the strict reader must
/// never be the only line of defense against a caller constructing
/// Complete-without-finished_at or Rescued-with-finished_at.
/// TYPED FAILURE (re-review Wave-2 #6): the recorded refusal keeps its
/// checkpoint code (e.g. restore/consequence-out-of-range) — never
/// flattened into an opaque io error.
///
/// CAPABILITY NOTE (round-9 public-surface audit): this is NOT a live-tree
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
    // An absent control directory is a real None (JS parity), not an error.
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
            // STRICT DECODING (re-review #4): from_utf8_lossy turns corrupt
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

/// Two-space JSON rendering — JS JSON.stringify(value, null, 2) shape,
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

/// Why measuring one target failed. Only CONTENT uncertainty may become a
/// divergent overwrite; structural failures refuse the write outright.
#[derive(Debug, Clone)]
pub enum MeasurementFailure {
    Content(checkpoint_format::CheckpointError),
    Structural(checkpoint_format::CheckpointError),
    /// The leaf VANISHED between lstat and open, confirmed by
    /// re-observation: nothing is at risk and there is nothing to write
    /// over — the entry is a FreshCreate (frozen verdict.state === "gone"
    /// parity; Wave 2 reclassifies immediately before execution).
    Vanished,
}

/// THE STABLE-OBSERVATION PRIMITIVE (re-review #4): digest one regular
/// file, and on ANY failure RE-OBSERVE through the handle before deciding
/// what the failure was. A parent swapped to a symlink between the initial
/// lstat and the open surfaces as fs/type-mismatch during hashing — that
/// is STRUCTURAL. A leaf removed before its open surfaces as Ok(None)
/// from hash_file_streaming (checkpoint-fs rooted.rs:817) — that is
/// VANISHED, never a manufactured budget error and never writable-content
/// uncertainty. Only a still-regular file at the same relative path keeps
/// the content verdict.
pub fn measure_content(
    rooted: &checkpoint_fs::PlatformRootedDir,
    path: &str,
    expected_digest: &str,
) -> Result<bool, MeasurementFailure> {
    use checkpoint_fs::backend::EntryKind;
    let outcome =
        rooted.hash_file_streaming(path, checkpoint_fs::budget::ByteBudget::FILES_CONTENT);
    match outcome {
        Ok(Some((_, hex))) => Ok(hex.eq_ignore_ascii_case(expected_digest)),
        // THE LAW IS "ON ANY FAILURE RE-OBSERVE" — including Ok(None):
        // per checkpoint-fs it means absent/vanished before opening, so
        // routing it into Content here would bypass re-observation and
        // fabricate bytes-at-risk from stale metadata (re-review #5).
        Ok(None) | Err(_) => match rooted.metadata(path) {
            // Confirmed gone under this relative path: a FreshCreate,
            // not content loss, not a refusal.
            Ok(None) => Err(MeasurementFailure::Vanished),
            // Still a regular file: the loss is in its bytes, not in the
            // path's shape — genuine content uncertainty (the original
            // error carried through verbatim when there was one).
            Ok(Some(meta)) if meta.kind == EntryKind::File => {
                Err(MeasurementFailure::Content(
                    outcome.err().unwrap_or_else(|| {
                        checkpoint_format::error::refusal(
                            "restore/content-unmeasurable",
                            "no content could be read for an observed regular file",
                            checkpoint_format::JsonObject::from([(
                                "path",
                                JsonValue::from(path),
                            )]),
                        )
                    }),
                ))
            }
            // Symlink / directory / refused: the PATH went structural.
            // Rooted execution would refuse here.
            Ok(Some(_)) => Err(MeasurementFailure::Structural(
                outcome.err().unwrap_or_else(|| {
                    checkpoint_format::error::refusal(
                        "fs/type-mismatch",
                        format!(
                            "{path:?} changed shape between observation and measurement; rooted execution refuses to write through an unstable path"
                        ),
                        checkpoint_format::JsonObject::from([("path", JsonValue::from(path))]),
                    )
                }),
            )),
            Err(e2) => Err(MeasurementFailure::Structural(e2)),
        },
    }
}
