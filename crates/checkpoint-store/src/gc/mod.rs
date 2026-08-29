//! Conservative store collection: fresh mark, durable decision, witnessed sweep.

mod plan;
mod receipts;
mod render;

use std::path::PathBuf;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use checkpoint_history::{ReachableSet, StoreReader, WalkOutcome};

use crate::lock::with_lock_on_authority;

pub(crate) const DEFAULT_GRACE_MS: f64 = 3_600_000.0;

/// The exact four irreversible collection crash boundaries.
pub const GC_CRASH_POINTS: &[&str] = &[
    "gc:receipts-written-nothing-swept",
    "gc:records-deleted-blobs-pending",
    "gc:blob-deleted-index-unwritten",
    "gc:sweep-done-run-unclosed",
];

/// One GC invocation. A non-consented request is an unlocked read-only report;
/// a consented request performs a fresh decide-check-write transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcRequest {
    /// Selected store-root path; the engine opens one authority before observation.
    pub root: PathBuf,
    /// Whether to run the irreversible sweep (`checkpoint gc --yes`).
    pub consented: bool,
    /// Explicit CLI project assertion, when the caller supplied `--project`.
    pub project_id: Option<String>,
}

/// The single machine/human projection returned by the store owner.
#[derive(Debug, Clone, PartialEq)]
pub struct GcOutcome {
    /// Complete insertion-ordered machine payload.
    pub payload: JsonObject,
    /// Complete human lines, without trailing newline characters.
    pub lines: Vec<String>,
}

pub(crate) struct MarkPlan {
    marked: ReachableSet,
    plan: plan::CollectionPlan,
    authority: PlatformRootedDir,
}

fn now_ms() -> f64 {
    if let Ok(raw) = std::env::var("CHECKPOINT_RS_NOW_MS") {
        return raw.trim().parse::<f64>().unwrap_or(f64::NAN);
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64() * 1000.0)
        .unwrap_or(f64::NAN)
}

fn cannot_assess(prefix: &str, reason: String, detail: JsonObject) -> CheckpointError {
    refusal(
        "gc/cannot-assess",
        format!("{prefix} ({reason})"),
        JsonObject::from([
            ("reason", JsonValue::from(reason)),
            ("detail", JsonValue::Object(detail)),
            (
                "recover",
                JsonValue::from(
                    "resolve what could not be read, then re-run; a short root list is the exact shape of the accident",
                ),
            ),
        ]),
    )
}

fn validate_store_config(
    root: &std::path::Path,
    authority: &PlatformRootedDir,
    project_id: Option<&str>,
) -> Result<(), CheckpointError> {
    let Some(bytes) = authority.read_file_bounded(
        checkpoint_format::config::STORE_FILE,
        ByteBudget::STORE_CONFIG,
    )?
    else {
        return Err(cannot_assess(
            "refusing to collect a store without a validated configuration",
            "store-config-missing".to_string(),
            JsonObject::from([("path", JsonValue::from(root.display().to_string()))]),
        ));
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        refusal(
            "json/invalid-utf8",
            "input is not valid UTF-8",
            JsonObject::from([("path", JsonValue::from(root.display().to_string()))]),
        )
    })?;
    let config = checkpoint_format::config::decode_config(text, &root.display().to_string())?;
    if let Some(project_id) = project_id {
        checkpoint_format::config::assert_store_ownership(
            &config,
            project_id,
            config.root_id().unwrap_or(""),
            &root.display().to_string(),
        )?;
    }
    Ok(())
}

fn mark_and_plan(
    root: &std::path::Path,
    authority: PlatformRootedDir,
    project_id: Option<&str>,
) -> Result<MarkPlan, CheckpointError> {
    authority.revalidate_binding()?;
    crate::seam::pause_point("gc:authority-opened-before-mark");
    validate_store_config(root, &authority, project_id)?;
    let store = StoreReader::from_authority(root, &authority)?;
    let found = store
        .roots(now_ms())
        .map_err(|error| error.into_checkpoint("enumerate collection roots"))?;
    let collected = match found {
        WalkOutcome::Complete(found) => found,
        WalkOutcome::CannotTell { reason, detail } => {
            return Err(cannot_assess(
                "refusing to plan a collection: the root set could not be enumerated",
                reason,
                detail,
            ));
        }
    };
    authority.revalidate_binding()?;
    let marked = store
        .reachable(&collected.roots)
        .map_err(|error| error.into_checkpoint("walk collection reachability"))?;
    let marked = match marked {
        WalkOutcome::Complete(marked) => marked,
        WalkOutcome::CannotTell { reason, detail } => {
            return Err(cannot_assess(
                "refusing to plan a collection from an incomplete reachability walk",
                reason,
                detail,
            ));
        }
    };
    authority.revalidate_binding()?;
    crate::seam::pause_point("gc:marked-before-plan");
    let plan = plan::build(
        &authority,
        root,
        &marked,
        collected.journal,
        now_ms,
        DEFAULT_GRACE_MS,
    )?;
    authority.revalidate_binding()?;
    Ok(MarkPlan {
        marked,
        plan,
        authority,
    })
}

/// Plan or execute one collection through the canonical store owner.
pub fn garbage_collect(request: GcRequest) -> Result<GcOutcome, CheckpointError> {
    if !request.consented {
        let authority = PlatformRootedDir::open(&request.root)?;
        let plan = mark_and_plan(&request.root, authority, request.project_id.as_deref())?.plan;
        let mut payload = plan.payload();
        payload.set("sweep", JsonValue::Null);
        payload.set("consented", JsonValue::Bool(false));
        let mut lines = render::collection(&plan);
        lines.push(if plan.collectable.is_empty() {
            "Nothing is collectable, so --yes would free nothing.".to_string()
        } else {
            format!(
                "To FREE those {} object(s), {} bytes, re-run: checkpoint gc --yes   (this run deleted nothing)",
                plan.collectable.len(),
                checkpoint_format::parse::js_number_to_string(plan.collectable_bytes)
            )
        });
        return Ok(GcOutcome { payload, lines });
    }

    let authority = PlatformRootedDir::open(&request.root)?;
    crate::seam::pause_point("gc:authority-opened-before-lock");
    let transaction_authority = authority.try_clone()?;
    with_lock_on_authority(&request.root, &authority, "gc", |_lock| {
        authority.revalidate_binding()?;
        crate::seam::pause_point("gc:lock-bound-before-mark");
        let pending = receipts::pending_runs(&authority)?;
        receipts::recover_pending_transitions(&authority, &pending)?;
        let MarkPlan {
            marked,
            mut plan,
            authority,
        } = mark_and_plan(
            &request.root,
            transaction_authority,
            request.project_id.as_deref(),
        )?;
        crate::seam::pause_point("gc:planned-before-receipts");
        let resurrected = receipts::resurrected(&pending, &marked);
        let run = receipts::new_run_id(now_ms())?;
        let sweep = receipts::sweep(
            &authority,
            &request.root,
            &run,
            &mut plan,
            &resurrected,
            now_ms,
        )?;
        for old in &pending {
            receipts::close_pending(&authority, old, &run, now_ms())?;
        }
        let mut payload = plan.payload();
        payload.set("sweep", JsonValue::Object(sweep.clone()));
        payload.set("consented", JsonValue::Bool(true));
        let mut lines = render::collection(&plan);
        lines.extend(render::sweep(&sweep));
        Ok(GcOutcome { payload, lines })
    })
}
