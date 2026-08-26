//! THE DESTRUCTIVE RESTORE (`executeRestoreFiles`, files-restore.mjs:839).
//!
//! Laws carried from the oracle, each load-bearing:
//! - RESCUE IS REQUIRED and there is no flag beside it.
//! - The durable intent is written BEFORE anything is unlinked, and again
//!   at every phase boundary — a kill anywhere leaves a record naming the
//!   phase it never got past and the rescue that recovers it.
//! - Every delete and write is RE-CHECKED one syscall away, never trusted
//!   from the description moment (the dry-run-then-confirm gap IS that
//!   window). R-G4-1: handle refusals supersede classification.
//! - A link is unlinked AS A LINK; a manifest link is rewritten as a link;
//!   content lands through staged-write + rename that never follows a
//!   final-component link (`durable_write` through the authority).
//! - Husks go LAST: `rmdir` is asked its question about the FINAL tree,
//!   and its inability to remove a non-empty directory IS the guard.

use std::path::PathBuf;

use checkpoint_cas::BlobReader;
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::announce::{
    assess_delete_set, render_announcement, Announcement, CapturedPaths, DeleteThresholds,
    ManifestEntry,
};
use crate::describe::{
    apply_emptied_report, derive_emptied_directories, describe_delete_set, describe_write_set,
    inspect_intent, measure_content, record_intent, RestoreInspection, RestoreIntent, RestorePhase,
};
use crate::rescue::RescueSink;

/// Everything a destructive restore acts on. Assembled by composition above
/// the planning surfaces; `prove` will feed the SAME core.
#[derive(Clone)]
pub struct RestorePlan {
    pub delete_paths: Vec<String>,
    /// THE SOURCE WITNESS (re-review Wave-2 P1): the checkpoint tip being
    /// restored from. Part of the plan identity — a moved tip stales every
    /// outstanding token.
    pub source_tip: Option<String>,
    pub entries: Vec<ManifestEntry>,
    /// Real-resolved store root (boundary `"checkpoint-store"`), if any.
    pub store_root_real: Option<PathBuf>,
    pub floor_paths: Vec<PathBuf>,
    /// Plan-known boundary facts (distinct from runtime discoveries).
    pub protected_by_boundary: Vec<(String, String)>,
    pub inert_by_boundary: Vec<(String, String)>,
    /// THE DIFFERENT-ROOT FACT (Wave-2 review #4): planned acceptance of
    /// restoring outside the captured root. Part of consent identity and
    /// copied into every announcement — the loudest renderer line must be
    /// bound by the receipt like everything else.
    pub root_override: Option<RootOverrideEvidence>,
}

/// Typed expected/actual root identities for an accepted override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootOverrideEvidence {
    pub expected_root_id: String,
    pub actual_root_id: String,
}

impl RestorePlan {
    /// THE STABLE PLAN IDENTITY (re-review Wave-2 P1): a canonical digest
    /// over the root witness, the exact planned effects, AND every
    /// effect-bearing boundary policy — store/floor boundaries and plan-
    /// known protected/inert rows decide what executes, so they are part
    /// of the identity. Confirmation and resume bind to THIS.
    pub fn digest(&self, root_id: &str) -> Result<String, CheckpointError> {
        let int = |v: u64| -> Result<JsonValue, CheckpointError> {
            i64::try_from(v).map(JsonValue::Int).map_err(|_| {
                refusal(
                    "restore/plan-out-of-range",
                    format!("plan size {v} exceeds the safe integer range"),
                    JsonObject::new(),
                )
            })
        };
        use checkpoint_format::JsonObject;
        let mut writes: Vec<JsonValue> = Vec::new();
        for e in &self.entries {
            match e {
                ManifestEntry::File {
                    path,
                    digest,
                    size,
                    mode,
                } => writes.push(JsonValue::Object(JsonObject::from([
                    ("kind", JsonValue::from("file")),
                    ("path", JsonValue::from(path.as_str())),
                    ("digest", JsonValue::from(digest.as_str())),
                    ("size", int(*size)?),
                    (
                        "mode",
                        mode.map(|m| JsonValue::Int(i64::from(m)))
                            .unwrap_or(JsonValue::Null),
                    ),
                ]))),
                ManifestEntry::Link { path, target } => {
                    writes.push(JsonValue::Object(JsonObject::from([
                        ("kind", JsonValue::from("link")),
                        ("path", JsonValue::from(path.as_str())),
                        ("target", JsonValue::from(target.as_str())),
                    ])));
                }
            }
        }
        let mut deletes: Vec<&String> = self.delete_paths.iter().collect();
        deletes.sort();
        // EFFECT-BEARING POLICY IS IDENTITY TOO (re-review #2): removing an
        // inert row or moving a floor must stale every outstanding token.
        let opt_path = |p: &Option<PathBuf>| {
            p.as_deref()
                .map(|p| JsonValue::from(p.to_string_lossy().to_string()))
                .unwrap_or(JsonValue::Null)
        };
        let pairs = |rows: &[(String, String)]| {
            let mut v: Vec<(String, String)> = rows.to_vec();
            v.sort();
            JsonValue::Array(
                v.into_iter()
                    .map(|(a, b)| {
                        JsonValue::Object(JsonObject::from([
                            ("path", JsonValue::from(a.as_str())),
                            ("why", JsonValue::from(b.as_str())),
                        ]))
                    })
                    .collect(),
            )
        };
        let floors: Vec<String> = self
            .floor_paths
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let value = JsonValue::Object(JsonObject::from([
            ("root_id", JsonValue::from(root_id)),
            ("source_tip", opt_path_src(&self.source_tip)),
            (
                "deletes",
                JsonValue::Array(
                    deletes
                        .into_iter()
                        .map(|d| JsonValue::from(d.as_str()))
                        .collect(),
                ),
            ),
            ("writes", JsonValue::Array(writes)),
            ("store_root", opt_path(&self.store_root_real)),
            (
                "floor_paths",
                JsonValue::Array(floors.iter().map(|f| JsonValue::from(f.as_str())).collect()),
            ),
            ("protected_by_boundary", pairs(&self.protected_by_boundary)),
            ("inert_by_boundary", pairs(&self.inert_by_boundary)),
            (
                "root_override",
                match &self.root_override {
                    None => JsonValue::Null,
                    Some(ro) => JsonValue::Object(JsonObject::from([
                        ("expected", JsonValue::from(ro.expected_root_id.as_str())),
                        ("actual", JsonValue::from(ro.actual_root_id.as_str())),
                    ])),
                },
            ),
        ]));
        let bytes = checkpoint_format::canonical_bytes(&value)?;
        Ok(checkpoint_format::sha256_hex(&bytes))
    }

    /// The MEASURED CONSEQUENCE identity: a LOSSLESS canonical projection
    /// of the complete typed Announcement + Assessment. Canonical
    /// serialization for CheckpointError = {code, message, detail} with the
    /// detail canonicalized; every collection is order-normalized; no
    /// safety-relevant row or field is omitted.
    pub fn consequence_digest(
        announcement: &Announcement,
        assessment: &crate::announce::Assessment,
        captured: Option<&CapturedPaths>,
    ) -> Result<String, CheckpointError> {
        use checkpoint_format::JsonObject;
        let int = |v: u64| -> Result<JsonValue, CheckpointError> {
            i64::try_from(v).map(JsonValue::Int).map_err(|_| {
                refusal(
                    "restore/consequence-out-of-range",
                    format!("measured value {v} exceeds the safe integer range"),
                    JsonObject::new(),
                )
            })
        };
        let usize_int = |v: usize| -> Result<JsonValue, CheckpointError> {
            u64::try_from(v).map_err(|_| unreachable!()).and_then(&int)
        };
        // CANONICAL CheckpointError projection: code + message + canonical
        // detail — two errors differing only in message/detail never share
        // a receipt.
        let err_obj = |e: &CheckpointError| -> Result<JsonValue, CheckpointError> {
            let detail_canonical =
                checkpoint_format::canonical_bytes(&JsonValue::Object(e.detail.clone()))?;
            Ok(JsonValue::Object(JsonObject::from([
                ("code", JsonValue::from(e.code)),
                ("message", JsonValue::from(e.message.as_str())),
                (
                    "detail",
                    JsonValue::from(String::from_utf8(detail_canonical).map_err(|_| {
                        refusal(
                            "restore/detail-not-utf8",
                            "error detail bytes are not UTF-8",
                            JsonObject::new(),
                        )
                    })?),
                ),
            ])))
        };
        let path_detail_rows = |items: &[(String, String)]| -> Result<JsonValue, CheckpointError> {
            let mut v: Vec<(String, String)> = items.to_vec();
            v.sort();
            Ok(JsonValue::Array(
                v.into_iter()
                    .map(|(a, b)| {
                        JsonValue::Object(JsonObject::from([
                            ("path", JsonValue::from(a.as_str())),
                            ("detail", JsonValue::from(b.as_str())),
                        ]))
                    })
                    .collect(),
            ))
        };
        let sorted_strs = |items: Vec<String>| -> Result<JsonValue, CheckpointError> {
            let mut v = items;
            v.sort();
            Ok(JsonValue::Array(
                v.iter().map(|s| JsonValue::from(s.as_str())).collect(),
            ))
        };
        let display = |p: &std::path::PathBuf| p.display().to_string();
        // ONE SERIALIZATION (Wave-3 re-review P1): the receipt embeds the
        // canonical announcement/assessment objects from the SHARED
        // fallible serializer — ceremony and consent cannot drift.
        let announcement_canonical = crate::consequence_json::announcement_json(announcement)?;
        let assessment_canonical = crate::consequence_json::assessment_json(assessment, captured)?;

        let mut deletes: Vec<JsonValue> = Vec::new();
        for d in &announcement.deletes {
            deletes.push(JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(d.path.as_str())),
                ("size", int(d.size)?),
                ("is_link", JsonValue::Bool(d.is_link)),
            ])));
        }
        // NO SENTINEL: canonicalization failure refuses.
        let mut delete_keys: Vec<(String, JsonValue)> = Vec::new();
        for row in deletes {
            let k = checkpoint_format::stringify_json(&row).map_err(|e| {
                refusal(
                    "restore/consequence-unserializable",
                    e.to_string(),
                    JsonObject::new(),
                )
            })?;
            delete_keys.push((k, row));
        }
        delete_keys.sort_by(|a, b| a.0.cmp(&b.0));
        let deletes: Vec<JsonValue> = delete_keys.into_iter().map(|(_, v)| v).collect();
        let mut overwrites: Vec<JsonValue> = Vec::new();
        for o in &announcement.overwrites {
            overwrites.push(JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(o.path.as_str())),
                ("bytes_at_risk", int(o.bytes_at_risk)?),
                (
                    "new_size",
                    match o.new_size {
                        Some(n) => int(n)?,
                        None => JsonValue::Null,
                    },
                ),
                ("is_link", JsonValue::Bool(o.is_link)),
            ])));
        }
        let mut overwrite_keys: Vec<(String, JsonValue)> = Vec::new();
        for row in overwrites {
            let k = checkpoint_format::stringify_json(&row).map_err(|e| {
                refusal(
                    "restore/consequence-unserializable",
                    e.to_string(),
                    JsonObject::new(),
                )
            })?;
            overwrite_keys.push((k, row));
        }
        overwrite_keys.sort_by(|a, b| a.0.cmp(&b.0));
        let overwrites: Vec<JsonValue> = overwrite_keys.into_iter().map(|(_, v)| v).collect();
        let mut kept: Vec<(String, String)> = announcement
            .kept_dirs
            .iter()
            .map(|(d, n)| (d.clone(), n.to_string()))
            .collect();
        kept.sort();
        let mut refused: Vec<JsonObject> = Vec::new();
        for r in &announcement.write_refused {
            let mut all = JsonObject::from([("path", JsonValue::from(r.path.as_str()))]);
            match &r.kind {
                crate::announce::RefusalKind::OutsideRoot(resolved) => {
                    all.set("kind", JsonValue::from("outside-root"));
                    all.set("resolved", JsonValue::from(display(resolved)));
                }
                crate::announce::RefusalKind::Boundary { boundary, resolved } => {
                    all.set("kind", JsonValue::from("boundary"));
                    all.set("boundary", JsonValue::from(boundary.as_str()));
                    all.set("resolved", JsonValue::from(display(resolved)));
                }
                crate::announce::RefusalKind::ContentUnmeasurableButWritable(e) => {
                    all.set("kind", JsonValue::from("content-unmeasurable"));
                    if let JsonValue::Object(o) = err_obj(e)? {
                        for (k, v) in o.iter() {
                            all.set(format!("error.{k}").as_str(), v.clone());
                        }
                    }
                }
                crate::announce::RefusalKind::StructuralRefusal(e) => {
                    all.set("kind", JsonValue::from("structural"));
                    if let JsonValue::Object(o) = err_obj(e)? {
                        for (k, v) in o.iter() {
                            all.set(format!("error.{k}").as_str(), v.clone());
                        }
                    }
                }
            }
            refused.push(all);
        }
        refused.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        let mut blocked: Vec<(String, String)> = announcement
            .blocked_writes
            .iter()
            .map(|b| (b.path.clone(), display(&b.resolved)))
            .collect();
        blocked.sort();

        let value = JsonValue::Object({
            let mut o = JsonObject::new();
            o.set("root", JsonValue::from(announcement.root.as_str()));
            o.set("deletes", JsonValue::Array(deletes));
            o.set("overwrites", JsonValue::Array(overwrites));
            o.set("creates", sorted_strs(announcement.creates.clone())?);
            o.set("relinks", sorted_strs(announcement.relinks.clone())?);
            o.set("verified_count", usize_int(announcement.verified_count)?);
            o.set(
                "emptied_dirs",
                sorted_strs(announcement.emptied_dirs.clone())?,
            );
            o.set("kept_dirs", path_detail_rows(&kept)?);
            o.set(
                "gone_deletes",
                sorted_strs(announcement.gone_deletes.clone())?,
            );
            o.set(
                "escaped_deletes",
                path_detail_rows(
                    &announcement
                        .escaped_deletes
                        .iter()
                        .map(|(p, r)| (p.clone(), display(r)))
                        .collect::<Vec<_>>(),
                )?,
            );
            o.set(
                "boundary_escaped_deletes",
                path_detail_rows(
                    &announcement
                        .boundary_escaped_deletes
                        .iter()
                        .map(|(p, b, r)| (p.clone(), format!("{b}|{}", display(r))))
                        .collect::<Vec<_>>(),
                )?,
            );
            o.set(
                "directory_collisions",
                sorted_strs(announcement.directory_collisions.clone())?,
            );
            let mut cannot_tell_rows: Vec<(String, String)> = Vec::new();
            for (p, e) in &announcement.cannot_tell_deletes {
                // LOSSLESS: canonical CheckpointError projection — code +
                // message + canonical detail — same as write refusals.
                let detail =
                    checkpoint_format::canonical_bytes(&JsonValue::Object(e.detail.clone()))?;
                cannot_tell_rows.push((
                    p.clone(),
                    format!(
                        "{}|{}|{}",
                        e.code,
                        e.message,
                        String::from_utf8_lossy(&detail)
                    ),
                ));
            }
            o.set("cannot_tell_deletes", path_detail_rows(&cannot_tell_rows)?);
            o.set(
                "orphan_staging",
                sorted_strs(announcement.orphan_staging.clone())?,
            );
            o.set(
                "protected_by_boundary",
                path_detail_rows(&announcement.protected_by_boundary)?,
            );
            o.set(
                "inert_by_boundary",
                path_detail_rows(&announcement.inert_by_boundary)?,
            );
            o.set("blocked_writes", path_detail_rows(&blocked)?);
            let mut refused_sorted = refused;
            refused_sorted.sort_by_key(|o| {
                o.get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            });
            o.set(
                "write_refusals",
                JsonValue::Array(refused_sorted.into_iter().map(JsonValue::Object).collect()),
            );
            o.set(
                "never_captured",
                sorted_strs(assessment.never_captured.clone())?,
            );
            o.set("unusual", JsonValue::Bool(assessment.unusual));
            o.set("cannot_tell", JsonValue::Bool(assessment.cannot_tell));
            o.set("reasons", path_detail_rows(&assessment.reasons)?);
            o.set(
                "root_override",
                match &announcement.root_override {
                    None => JsonValue::Null,
                    Some(ro) => JsonValue::Object(JsonObject::from([
                        ("expected", JsonValue::from(ro.expected_root_id.as_str())),
                        ("actual", JsonValue::from(ro.actual_root_id.as_str())),
                    ])),
                },
            );
            // ONE SERIALIZATION (Wave-3 re-review P1): the receipt embeds
            // the canonical objects from the SHARED fallible serializer —
            // ceremony and consent cannot drift.
            o.set("announcement_canonical", announcement_canonical);
            o.set("assessment_canonical", assessment_canonical);
            o
        });
        Ok(checkpoint_format::sha256_hex(
            &checkpoint_format::canonical_bytes(&value)?,
        ))
    }
}

fn opt_path_src(v: &Option<String>) -> JsonValue {
    v.as_deref().map(JsonValue::from).unwrap_or(JsonValue::Null)
}

/// A TYPED CONFIRMATION RECEIPT (re-review Wave-2 P1): bound to the exact
/// plan identity and root witness. A plain boolean authorizes whatever is
/// recomputed later; this token refuses stale plans by construction.
/// Constructed only through [`confirm_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentToken {
    pub(crate) plan_digest: String,
    pub(crate) root_identity: String,
    pub(crate) consequence_digest: String,
    pub(crate) confirmed_unusual: bool,
}

/// Mint a confirmation receipt for THIS OBSERVED CONSEQUENCE against THIS
/// live authority (re-review Wave-2 P1): the announcement and assessment
/// are DERIVED HERE and their digest is bound into the token. A receipt is
/// for what was measured, never for whatever gets recomputed later.
#[allow(clippy::too_many_arguments)]
pub fn confirm_plan(
    authority: &crate::LiveTreeAuthority,
    plan: &RestorePlan,
    captured_paths: Option<&CapturedPaths>,
    thresholds: DeleteThresholds,
    accept_unusual: bool,
) -> Result<ConsentToken, CheckpointError> {
    let root_id = authority.identity_summary();
    let plan_digest = plan.digest(&root_id)?;
    let announcement = build_announcement(authority, plan)?;
    let assessment = assess_delete_set(&announcement, captured_paths, thresholds);
    // THE CEREMONY'S DOOR: an unusual or unanswerable set refuses right
    // here unless the explicit second confirmation was given.
    if (assessment.unusual || assessment.cannot_tell) && !accept_unusual {
        return Err(refuse(
            if assessment.cannot_tell {
                "restore/cannot-assess-delete-set"
            } else {
                "restore/unusual-delete-set"
            },
            "refusing to confirm without a second confirmation: this delete set is unusual or cannot be assessed",
            JsonObject::new(),
        ));
    }
    Ok(ConsentToken {
        plan_digest,
        root_identity: root_id,
        consequence_digest: RestorePlan::consequence_digest(
            &announcement,
            &assessment,
            captured_paths,
        )?,
        confirmed_unusual: accept_unusual,
    })
}

/// Executor inputs beyond the plan.
pub struct ExecuteArgs {
    pub control_dir: PathBuf,
    pub resume: bool,
    pub dry_run: bool,
}

#[derive(Debug)]
pub struct ExecuteOutcome {
    pub announcement: Announcement,
    pub lines: Vec<String>,
    pub deleted: Vec<String>,
    pub skipped: Vec<String>,
    pub written: Vec<String>,
    pub verified: Vec<String>,
    pub mode_repaired: Vec<String>,
    /// THREE MODE NUMBERS, NOT ONE (frozen executor): a path the platform
    /// could not ask about is NEVER reported as verified.
    pub mode_unclaimed: Vec<String>,
    pub mode_unenforceable: Vec<String>,
    pub removed_dirs: Vec<String>,
    pub kept_dirs: Vec<(String, String)>,
    pub rescue_ref: Option<String>,
    /// The rescue HEAD's name (discoverable identity): a caller can name
    /// it back to the store without scanning every head.
    pub rescue_head: Option<String>,
    pub resumed: bool,
}

fn refuse(code: &'static str, message: impl Into<String>, detail: JsonObject) -> CheckpointError {
    refusal(code, message, detail)
}

/// Registration law: names live in checkpoint-store's CRASH_POINTS; firing
/// requires both env arms, then abort()s like SIGKILL.
fn crash_point(name: &str) {
    checkpoint_store::seam::crash_point(name);
}

fn now_iso() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    checkpoint_store::init::iso_ms_utc(ms)
}

#[cfg(unix)]
const MODE_OBSERVABLE: bool = true;
#[cfg(not(unix))]
const MODE_OBSERVABLE: bool = false;

/// Perform the destructive restore.
#[allow(clippy::too_many_arguments)]
pub fn execute_restore<S: RescueSink>(
    authority: &crate::LiveTreeAuthority,
    plan: &RestorePlan,
    args: &ExecuteArgs,
    confirmation: Option<&ConsentToken>,
    rescue: Option<&S>,
    blobs: Option<&BlobReader>,
    captured_paths: Option<&CapturedPaths>,
    thresholds: DeleteThresholds,
) -> Result<ExecuteOutcome, CheckpointError> {
    let root_real = authority.root_real().to_path_buf();
    let rooted = authority.rooted();

    // ---- 0. DRY RUN: what is about to happen, WITHOUT it happening.
    // Returns before any requirement only a destructive run has — no
    // rescue, no control dir. It touches nothing.
    if args.dry_run {
        let announcement = build_announcement(authority, plan)?;
        let assessment = assess_delete_set(&announcement, captured_paths, thresholds);
        return Ok(ExecuteOutcome {
            rescue_head: None,
            lines: render_announcement(&announcement, &assessment),
            announcement,
            deleted: vec![],
            skipped: vec![],
            written: vec![],
            verified: vec![],
            mode_repaired: vec![],
            mode_unclaimed: vec![],
            mode_unenforceable: vec![],
            removed_dirs: vec![],
            kept_dirs: vec![],
            rescue_ref: None,
            resumed: false,
        });
    }

    if args.control_dir.as_os_str().is_empty() {
        return Err(refuse(
            "restore/no-control-dir",
            "execute needs the control directory the intent was written to",
            JsonObject::new(),
        ));
    }
    let Some(rescue) = rescue else {
        // THE RESCUE RULE, enforced at the only door into this module:
        // there is deliberately no flag to skip it.
        return Err(refuse(
            "restore/no-rescue",
            "a destructive restore requires a rescue sink; the pre-restore tree is captured before anything is unlinked and that is not optional",
            JsonObject::from([(
                "recover",
                JsonValue::from("pass a RescueSink — there is no flag to skip it"),
            )]),
        ));
    };

    // What does a FRESH PROCESS see about this control dir?
    let existing = inspect_intent(&args.control_dir).map_err(|e| {
        refusal(
            "restore/intent-inspect-failed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;

    // RESUME IS NOT A CONSENT BYPASS (re-review Wave-2 P1): only a
    // RESUMABLE (incomplete) intent admits resume. None / Complete /
    // Unreadable get typed refusals — resume over corrupt evidence would
    // capture a new rescue on top of it.
    let resuming = match (&existing, args.resume) {
        // A fresh run over an incomplete restore refuses (the original law).
                (RestoreInspection::Incomplete(_), true) => true,
        (RestoreInspection::None, true) => {
            return Err(refuse(
                "restore/resume-nothing-to-resume",
                "resume was requested but no restore intent exists for this control directory",
                JsonObject::new(),
            ))
        }
        (RestoreInspection::Complete(_), true) => {
            return Err(refuse(
                "restore/resume-already-complete",
                "the recorded restore already completed; run a fresh restore instead",
                JsonObject::new(),
            ))
        }
        (RestoreInspection::Unreadable { reason }, true) => {
            return Err(refuse(
                "restore/resume-intent-unreadable",
                format!(
                    "the recorded intent is unreadable ({reason}); recover from the rescue explicitly instead of resuming over corrupt evidence"
                ),
                JsonObject::new(),
            ))
        }
        (RestoreInspection::Incomplete(_), false) => {
            let phase = existing.phase().map(|p| p.as_str()).unwrap_or("?");
            return Err(refuse(
                "restore/incomplete-restore-present",
                format!(
                    "an earlier restore into this tree stopped at phase \"{phase}\" and was never completed"
                ),
                JsonObject::from([(
                    "recover",
                    JsonValue::from("re-run with resume, or recover from the recorded rescue ref"),
                )]),
            ));
        }
        // A fresh run with a clean (or absent) record: consent required.
        _ => false,
    };

    // RESUME BINDING (re-review Wave-2 P1): a resumed execution must be
    // bound to the RECORDED root and plan before anything is derived.
    let root_id = authority.identity_summary();
    if resuming {
        let RestoreInspection::Incomplete(prior) = &existing else {
            unreachable!("resuming implies an incomplete intent");
        };
        // LEGACY CLASSIFICATION (re-review Wave-2 #3): a frozen-JS intent
        // carries no plan_digest. It is INSPECTABLE but NOT
        // Rust-resumable — Rust cannot prove the supplied plan is the one
        // the JS run recorded. Recovery path: recover from the recorded
        // rescue ref, or let the JS engine drive its own resume.
        let Some(recorded_digest) = &prior.plan_digest else {
            return Err(refuse(
                "restore/resume-legacy-intent",
                "this intent was written by the frozen JavaScript engine and carries no plan binding; Rust cannot prove a supplied plan matches it. Recover from the recorded rescue ref, or resume with the original engine",
                JsonObject::new(),
            ));
        };
        if prior.root_id != root_id || *recorded_digest != plan.digest(&root_id)? {
            return Err(refuse(
                "restore/resume-plan-mismatch",
                "the supplied plan or live root does not match the recorded intent; recover from the rescue instead of resuming a different plan",
                JsonObject::new(),
            ));
        }
    }

    // RESUME BINDING (re-review Wave-2 P1): a resumed execution must be
    // bound to the RECORDED root and plan, not merely to the supplied one.
    // ---- 0b. ANNOUNCEMENT + ASSESSMENT, from the SAME derivation the
    // dry-run uses — computed BEFORE any consent comparison, so the token
    // is judged against what is about to happen, not what once was.
    let announcement = build_announcement(authority, plan)?;
    let assessment = assess_delete_set(&announcement, captured_paths, thresholds);

    if resuming {
        // AUTHORITY COMES FROM THE READABLE INTENT (re-review Wave-2 P1):
        // binding was already validated above (root witness + plan digest);
        // no new confirmation input exists on a resume, and the ORIGINAL
        // consent evidence, announced totals, reasons, start time, and
        // rescue identity are PRESERVED verbatim below.
    } else {
        // THE CONFIRMATION RECEIPT IS LOAD-BEARING and binds the exact plan,
        // root, AND measured consequence. A file changed after consent
        // stales the token even when inode and static plan did not.
        let Some(token) = confirmation else {
            return Err(refuse(
                "restore/no-confirmation",
                "a destructive restore needs a ConsentToken minted by confirm_plan against this exact observed consequence",
                JsonObject::new(),
            ));
        };
        let root_id = authority.identity_summary();
        let fresh_consequence =
            RestorePlan::consequence_digest(&announcement, &assessment, captured_paths)?;
        // THE SOURCE WITNESS IS RE-READ HERE (re-review Wave-2 #3): a
        // moved source head stales the receipt even when the caller keeps
        // presenting the original string.
        if let Some(tip) = &plan.source_tip {
            let Some(store) = plan.store_root_real.as_deref() else {
                return Err(refuse(
                    "restore/source-unwitnessable",
                    "the plan names a source tip but no source store root to verify it against",
                    JsonObject::new(),
                ));
            };
            // WITNESSED SHAPE: <head-name>@<immutable-record-id>. The HEAD
            // FILE IS RE-READ NOW; a moved tip refuses even though the
            // caller kept presenting the original string.
            let Some((head_name, recorded_id)) = tip.rsplit_once('@') else {
                return Err(refuse(
                    "restore/source-witness-shape",
                    format!(
                        "source tip {tip:?} is not a witnessed <head-name>@<record-id> value; build it through rescue::witness_source"
                    ),
                    JsonObject::new(),
                ));
            };
            let live = crate::rescue::resolve_head_record_id(store, head_name)?;
            if live != recorded_id {
                return Err(refuse(
                    "restore/source-tip-moved",
                    format!(
                        "the source checkpoint moved since confirmation (head {head_name:?} recorded {recorded_id}, now {live}); re-plan against the new tip"
                    ),
                    JsonObject::from([("recorded", JsonValue::from(tip.as_str()))]),
                ));
            }
        }
        if token.plan_digest != plan.digest(&root_id)?
            || token.root_identity != root_id
            || token.consequence_digest != fresh_consequence
        {
            return Err(refuse(
                "restore/stale-confirmation",
                "the plan, root, or measured consequence changed since confirmation; re-plan and confirm again",
                JsonObject::new(),
            ));
        }
        if (assessment.unusual || assessment.cannot_tell) && !token.confirmed_unusual {
            return Err(refuse(
                if assessment.cannot_tell {
                    "restore/cannot-assess-delete-set"
                } else {
                    "restore/unusual-delete-set"
                },
                "refusing without a second confirmation: this delete set is unusual or cannot be assessed",
                JsonObject::new(),
            ));
        }
    }

    // ---- 1. RESCUE FIRST. Nothing below this line may run before it. On a
    // resume the rescue already happened; re-capturing now would overwrite
    // a good rescue with a damaged one.
    let carried = match (&existing, args.resume) {
        // The ORIGINAL ref AND head are carried forward: re-capturing now
        // would overwrite a good rescue with a damaged one.
        (RestoreInspection::Incomplete(intent), true) => {
            (intent.rescue_ref.clone(), intent.rescue_head.clone())
        }
        _ => (String::new(), None),
    };
    let (rescue_ref, rescue_head) = if !carried.0.is_empty() {
        carried
    } else {
        // RE-WITNESS THE ROOT before handing its NAME to the rescue: the
        // safety net must capture the SAME directory the handle pins.
        authority.revalidate_binding().map_err(|e| {
            refusal(
                "restore/root-identity-changed",
                e.to_string(),
                JsonObject::new(),
            )
        })?;
        let r = rescue.capture(&root_real)?;
        (r.ref_, r.head)
    };
    if rescue_ref.is_empty() {
        return Err(refuse(
            "restore/rescue-failed",
            "the rescue capture produced no reference; refusing to delete anything without one",
            JsonObject::new(),
        ));
    }

    // On a resume the ORIGINAL durable evidence is PRESERVED verbatim —
    // consent decision, announced totals, unusual reasons, start time,
    // rescue identity — and only the phase advances. A fresh run mints new
    // evidence bound to its own confirmation receipt.
    let mut intent = if resuming {
        match &existing {
            RestoreInspection::Incomplete(prior) => (**prior).clone(),
            _ => unreachable!("resuming implies an incomplete intent"),
        }
    } else {
        let token = confirmation.expect("fresh runs require a confirmation receipt");
        RestoreIntent {
            phase: RestorePhase::Rescued,
            root: root_real.to_string_lossy().to_string(),
            root_id: root_id.clone(),
            rescue_ref: rescue_ref.clone(),
            rescue_head: rescue_head.clone(),
            announced: crate::describe::AnnouncedTotals {
                count: announcement.count(),
                total_bytes: announcement.total_bytes(),
                overwrite_count: announcement.overwrite_count(),
                overwrite_bytes: announcement.overwrite_bytes(),
            },
            confirmed_unusual: token.confirmed_unusual,
            unusual_reasons: assessment.reasons.iter().map(|(c, _)| c.clone()).collect(),
            planned_deletes: plan.delete_paths.clone(),
            planned_writes: plan.entries.iter().map(|e| e.path().to_string()).collect(),
            plan_digest: Some(token.plan_digest.clone()),
            started_at: now_iso(),
            finished_at: None,
        }
    };
    // THE INTENT EXISTS AND NAMES THE RESCUE, AND STILL NOTHING IS UNLINKED.
    record_intent(&args.control_dir, &intent)?;
    crash_point("restore:rescued-nothing-deleted");

    // ---- 2. DELETE PASS: re-checked one unlink away, not at plan time.
    authority.revalidate_binding().map_err(|e| {
        refusal(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    intent.phase = RestorePhase::Deleting;
    record_intent(&args.control_dir, &intent)?;
    let mut deleted = Vec::new();
    let mut skipped = Vec::new();
    for path in &plan.delete_paths {
        use crate::resolve::UnlinkResolution;
        match crate::resolve::resolve_for_unlink(
            authority,
            path,
            plan.store_root_real.as_deref(),
            &plan.floor_paths,
        ) {
            UnlinkResolution::Protected { boundary, .. } => {
                return Err(refuse(
                    "restore/boundary-escape",
                    format!(
                        "refusing to unlink {path}: it now resolves inside a protected boundary ({boundary})"
                    ),
                    JsonObject::from([
                        ("path", JsonValue::from(path.as_str())),
                        ("rescue_ref", JsonValue::from(rescue_ref.as_str())),
                    ]),
                ))
            }
            UnlinkResolution::Escaped { .. } => {
                return Err(refuse(
                    "restore/link-escape",
                    format!("refusing to unlink {path}: it resolves outside the restore root"),
                    JsonObject::from([("rescue_ref", JsonValue::from(rescue_ref.as_str()))]),
                ))
            }
            UnlinkResolution::Directory { .. } => {
                return Err(refuse(
                    "restore/unexpected-directory",
                    format!(
                        "refusing to unlink {path}: it is a directory and this executor never removes trees recursively"
                    ),
                    JsonObject::new(),
                ))
            }
            UnlinkResolution::CannotTell { error } => return Err(error),
            UnlinkResolution::Gone => {
                skipped.push(path.clone());
                continue;
            }
            // A LINK IS UNLINKED AS A LINK: the name goes, never the thing
            // at the other end.
            UnlinkResolution::Ok { .. } => rooted.remove_entry(path).map_err(|e| {
                refusal("restore/unlink-failed", e.to_string(), JsonObject::new())
            })?,
        }
        deleted.push(path.clone());
        crash_point("restore:mid-delete");
    }

    // ---- 3. WRITE PASS
    authority.revalidate_binding().map_err(|e| {
        refusal(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    intent.phase = RestorePhase::Writing;
    record_intent(&args.control_dir, &intent)?;
    crash_point("restore:deletes-done-writes-pending");

    let mut written = Vec::new();
    let mut verified = Vec::new();
    let mut mode_repaired = Vec::new();
    let mut mode_unclaimed = Vec::new();
    let mut mode_unenforceable = Vec::new();
    for entry in &plan.entries {
        let rel = entry.path();
        if plan.inert_by_boundary.iter().any(|(p, _)| p == rel)
            || plan.protected_by_boundary.iter().any(|(p, _)| p == rel)
        {
            continue;
        }
        // The FILESYSTEM'S OWN ANSWER, one write away from the syscall.
        match crate::write::resolve_for_write(
            authority,
            rel,
            plan.store_root_real.as_deref(),
            &plan.floor_paths,
        )
        .map_err(|e| {
            refusal(
                "restore/write-resolve-failed",
                e.to_string(),
                JsonObject::new(),
            )
        })? {
            crate::write::WriteResolution::Escaped { .. } => {
                return Err(refuse(
                    "restore/write-link-escape",
                    format!("refusing to write {rel}: it resolves outside the restore root"),
                    JsonObject::new(),
                ))
            }
            crate::write::WriteResolution::Protected { boundary, .. } => {
                return Err(refuse(
                    "restore/write-boundary-escape",
                    format!(
                    "refusing to write {rel}: it resolves inside a protected boundary ({boundary})"
                ),
                    JsonObject::new(),
                ))
            }
            crate::write::WriteResolution::Refused { error } => return Err(error),
            other => {
                let _ = other; // Ok / NeedsCreate (post-consent creation already ran)
            }
        }

        if let ManifestEntry::Link { target, .. } = entry {
            // create_symlink unlinks-for-replace AS THE THING IT IS; a
            // DIRECTORY in the way is a typed refusal, never a removal.
            rooted.create_symlink(rel, target).map_err(|e| {
                refusal("restore/link-unwritable", e.to_string(), JsonObject::new())
            })?;
            written.push(rel.to_string());
            continue;
        }

        let digest_size_mode = match entry {
            ManifestEntry::File {
                digest, size, mode, ..
            } => (digest, *size, *mode),
            ManifestEntry::Link { .. } => unreachable!(),
        };

        // INDEPENDENT of any plan: verify by digest at this site too.
        if let Ok(matches) = measure_content(rooted, rel, digest_size_mode.0) {
            if matches {
                // THE BYTES AGREE AND THE FILE MAY STILL BE WRONG (mode).
                let meta = rooted.metadata(rel).map_err(|e| {
                    refusal(
                        "restore/mode-observe-failed",
                        e.to_string(),
                        JsonObject::new(),
                    )
                })?;
                // THREE MODE NUMBERS, NOT ONE: repaired / never-recorded /
                // platform-cannot-ask. Unenforceable must NEVER read as
                // verified — the question was not answered either way.
                match mode_verdict(digest_size_mode.2, meta) {
                    ModeVerdict::Differs => {
                        rooted
                            .chmod(rel, digest_size_mode.2.unwrap_or(0o644))
                            .map_err(|e| {
                                refusal("restore/chmod-failed", e.to_string(), JsonObject::new())
                            })?;
                        mode_repaired.push(rel.to_string());
                    }
                    ModeVerdict::NoClaim => mode_unclaimed.push(rel.to_string()),
                    ModeVerdict::Unenforceable => mode_unenforceable.push(rel.to_string()),
                    ModeVerdict::Match => {}
                }
                verified.push(rel.to_string());
                continue;
            }
        }

        let Some(blob_reader) = blobs else {
            return Err(refuse(
                "restore/no-blobs",
                "restoring content needs a blob store",
                JsonObject::new(),
            ));
        };
        let hash = checkpoint_format::ContentHash::new(digest_size_mode.0.clone())?;
        let bytes = blob_reader.read_bytes(&hash)?;
        // Staged-write + rename THROUGH AUTHORITY: never follows a final-
        // component link; a directory in the way is a typed refusal.
        let write = match digest_size_mode.2 {
            // A FRESH FILE IS BORN WITH THE UMASK'S MODE, NOT THE
            // CHECKPOINT'S — fchmod on the STAGING fd before the rename.
            Some(mode) if MODE_OBSERVABLE => rooted.durable_write_with_mode(
                rel,
                &bytes,
                mode,
                checkpoint_fs::PublishOptions::ATOMIC_ONLY,
            ),
            _ => rooted.durable_write(rel, &bytes, checkpoint_fs::PublishOptions::ATOMIC_ONLY),
        };
        write.map_err(|e| refusal("restore/write-failed", e.to_string(), JsonObject::new()))?;
        written.push(rel.to_string());
    }

    // ---- 3b. THE HUSKS: after writes, never before; `rmdir` cannot remove
    // a non-empty directory, so the kernel refusal IS the guard.
    authority.revalidate_binding().map_err(|e| {
        refusal(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    let mut removed_dirs = Vec::new();
    let mut kept_dirs: Vec<(String, String)> = Vec::new();
    for dir in &announcement.emptied_dirs {
        // RE-RESOLVED here: containment via the walk itself; boundaries by name.
        let display = root_real.join(dir.replace('/', std::path::MAIN_SEPARATOR_STR));
        if crate::resolve::boundary_for(
            &display,
            &root_real,
            plan.store_root_real.as_deref(),
            &plan.floor_paths,
        )
        .is_some()
        {
            kept_dirs.push((dir.clone(), "protected boundary".to_string()));
            continue;
        }
        match rooted.remove_empty_dir(dir) {
            Ok(()) => removed_dirs.push(dir.clone()),
            Err(e) => kept_dirs.push((dir.clone(), e.code.to_string())),
        }
    }

    // ---- 4. DONE
    intent.phase = RestorePhase::Complete;
    intent.finished_at = Some(now_iso());
    record_intent(&args.control_dir, &intent)?;

    let lines = render_announcement(&announcement, &assessment);
    Ok(ExecuteOutcome {
        announcement,
        lines,
        deleted,
        skipped,
        written,
        verified,
        mode_repaired,
        mode_unclaimed,
        mode_unenforceable,
        removed_dirs,
        kept_dirs,
        rescue_ref: Some(rescue_ref),
        rescue_head: rescue_head.clone().filter(|h| !h.is_empty()),
        resumed: resuming,
    })
}

enum ModeVerdict {
    Match,
    Differs,
    NoClaim,
    Unenforceable,
}

/// `modeVerdict` (files-lane.mjs:388): three meanings, never collapsed —
/// repaired / never-recorded / platform-cannot-ask.
fn mode_verdict(
    entry_mode: Option<u32>,
    meta: Option<checkpoint_fs::backend::EntryMeta>,
) -> ModeVerdict {
    if !MODE_OBSERVABLE {
        return ModeVerdict::Unenforceable;
    }
    if entry_mode.is_none() {
        return ModeVerdict::NoClaim;
    }
    match meta {
        Some(meta) => {
            // EntryMeta carries mode as Option<u32> (None on platforms or
            // filesystems that cannot observe it).
            let observed = meta.mode.unwrap_or(0);
            let claimed = entry_mode.unwrap_or(0);
            if (observed & 0o7777) == (claimed & 0o7777) {
                ModeVerdict::Match
            } else {
                ModeVerdict::Differs
            }
        }
        // Cannot observe the mode here: the question was not answered
        // either way — never folded into Match or Differs.
        None => ModeVerdict::Unenforceable,
    }
}

/// One derivation for dry run AND real run: what the user was shown and
/// what will be refused-or-done are the same object.
fn build_announcement(
    authority: &crate::LiveTreeAuthority,
    plan: &RestorePlan,
) -> Result<Announcement, CheckpointError> {
    let root_label = authority.root_real().to_string_lossy().to_string();
    let mut announcement = describe_delete_set(
        authority,
        &root_label,
        &plan.delete_paths,
        plan.store_root_real.as_deref(),
        &plan.floor_paths,
    );
    let wd = describe_write_set(
        authority,
        &plan.entries,
        plan.store_root_real.as_deref(),
        &plan.floor_paths,
        &plan.protected_by_boundary,
        &plan.inert_by_boundary,
    )
    .map_err(|e| {
        refusal(
            "restore/describe-write-failed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    wd.apply_to(&mut announcement);
    let doomed = announcement.delete_paths();
    let report = derive_emptied_directories(authority, &doomed, &plan.entries).map_err(|e| {
        refusal(
            "restore/emptied-derive-failed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    apply_emptied_report(&report, &mut announcement);
    // THE DIFFERENT-ROOT FACT rides every announcement — dry run and real
    // run alike — so the operator sees the field they confirmed.
    announcement.root_override =
        plan.root_override
            .as_ref()
            .map(|ro| crate::announce::RootOverride {
                expected_root_id: ro.expected_root_id.clone(),
                actual_root_id: ro.actual_root_id.clone(),
            });
    Ok(announcement)
}
