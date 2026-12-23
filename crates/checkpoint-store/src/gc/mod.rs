//! Conservative store collection: fresh mark, durable decision, witnessed sweep.

mod plan;
mod prune;
mod receipts;
mod render;
mod rescue;
mod tmp_sweep;

use std::path::PathBuf;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use checkpoint_history::{ReachableSet, StoreReader, WalkOutcome};

use crate::lock::with_lock_on_authority;

pub(crate) const DEFAULT_GRACE_MS: f64 = 3_600_000.0;

/// The irreversible collection crash boundaries: the four sweep windows,
/// the two rescue-head closing windows (decisions durable but nothing
/// closed; a head removed but its progress row unwritten) and the receipt
/// retention window (ledger row durable, run directory not yet removed).
pub const GC_CRASH_POINTS: &[&str] = &[
    "gc:receipts-written-nothing-swept",
    "gc:records-deleted-blobs-pending",
    "gc:blob-deleted-index-unwritten",
    "gc:sweep-done-run-unclosed",
    "gc:head-decisions-written-none-closed",
    "gc:head-removed-progress-unwritten",
    "gc:overflow-row-written-run-unremoved",
    // Packs: the replacement packs are durable but the old ones untouched;
    // an old pack moved to its transition name but not yet finished; an old
    // pack finished but its objects' progress rows not yet written.
    "gc:pack-replacements-durable-old-present",
    "gc:pack-old-staged-unfinished",
    "gc:pack-old-removed-rows-unwritten",
    // Witnessed removal finish: 0-byte marker staged before atomic swap, and
    // swapped over the staged name before syncing the removals directory.
    "gc:removal-marker-created-before-swap",
    "gc:removal-marker-swapped-dir-unsynced",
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
    if let Some(now) = crate::seam::test_now_ms() {
        return now;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64() * 1000.0)
        .unwrap_or(f64::NAN)
}

/// Refuse a non-finite or negative clock before GC touches pending recovery
/// or closes any rescue head (an `inf` clock would otherwise age out every
/// workspace rescue before the horizon walk rejects the clock).
fn check_clock(now: f64) -> Result<(), CheckpointError> {
    if now.is_finite() && now >= 0.0 {
        return Ok(());
    }
    Err(refusal(
        "gc/cannot-assess",
        "refusing to collect: the clock is not a finite non-negative timestamp",
        JsonObject::from([
            ("reason", JsonValue::from("invalid-clock")),
            (
                "recover",
                JsonValue::from(
                    "check the system clock and re-run; GC will not age rescues or receipts against an invalid clock",
                ),
            ),
        ]),
    ))
}

/// The rescue bound reads every head before the mark. A head it cannot read
/// is the same verdict the root walk would reach (the root set cannot be
/// enumerated), so it refuses under the collector's one assessment code
/// rather than leaking the reader's own refusal; the original is kept in the
/// detail.
fn rescue_cannot_assess(error: CheckpointError) -> CheckpointError {
    if error.code == "gc/cannot-assess" {
        return error;
    }
    cannot_assess(
        "refusing to plan a collection: the rescue heads could not be assessed",
        error.message.clone(),
        JsonObject::from([
            ("code", JsonValue::from(error.code)),
            ("detail", JsonValue::Object(error.detail)),
        ]),
    )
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
) -> Result<checkpoint_format::StoreConfig, CheckpointError> {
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
    Ok(config)
}

fn mark_and_plan(
    root: &std::path::Path,
    authority: PlatformRootedDir,
    project_id: Option<&str>,
    closing_heads: &[String],
    pins: &crate::broker_pins::PinSnapshot,
    now: f64,
) -> Result<MarkPlan, CheckpointError> {
    authority.revalidate_binding()?;
    crate::seam::pause_point("gc:authority-opened-before-mark");
    validate_store_config(root, &authority, project_id)?;
    let store = StoreReader::from_authority(root, &authority)?;
    let found = store
        .roots_closing(now, closing_heads)
        .map_err(|error| error.into_checkpoint("enumerate collection roots"))?;
    let mut collected = match found {
        WalkOutcome::Complete(found) => found,
        WalkOutcome::CannotTell { reason, detail } => {
            return Err(cannot_assess(
                "refusing to plan a collection: the root set could not be enumerated",
                reason,
                detail,
            ));
        }
    };
    collected.roots.extend(pins.roots.iter().cloned());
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
    let plan = plan::build(&authority, root, &marked, collected.journal, now)?;
    authority.revalidate_binding()?;
    Ok(MarkPlan {
        marked,
        plan,
        authority,
    })
}

fn preview(
    request: &GcRequest,
    ask: AskWorkspaces<'_>,
    authority: PlatformRootedDir,
    now: f64,
) -> Result<GcOutcome, CheckpointError> {
    let (rescue_plan, pins) = {
        let config =
            validate_store_config(&request.root, &authority, request.project_id.as_deref())?;
        let pins = crate::broker_pins::gc_snapshot(&request.root, &authority, &config)?;
        let root_text = request.root.display().to_string();
        let limit = config.max_rescue_heads(&root_text)?;
        let days = config.workspace_rescue_days(&root_text)?;
        // Read where it is needed (by `ask`), and refused if damaged also when it is not.
        config.removed_worktree_days(&root_text)?;
        let store = StoreReader::from_authority(&request.root, &authority)?;
        let plan = rescue::plan_with_pins(
            &authority,
            &store,
            limit,
            days,
            now,
            &pins.checkpoint_ids,
            &ask(now)?,
        )
        .map_err(rescue_cannot_assess)?;
        (plan, pins)
    };
    let stale_tmp = tmp_sweep::find(&authority, now);
    let post_authority = authority.try_clone()?;
    // The preview marks AS IF the planned heads were closed, so what it
    // reports freeable is what `--yes` (which closes first) will find.
    let plan = mark_and_plan(
        &request.root,
        authority,
        request.project_id.as_deref(),
        &rescue_plan.closing(),
        &pins,
        now,
    )?
    .plan;
    // Preview remains read-only, including lock bookkeeping. Refuse rather
    // than retry if a pin generation, release, enrollment or other registry
    // byte changed while constructing this projection. Ordinary head preview
    // semantics remain an unlocked observation, not an atomic transaction.
    let post_config = validate_store_config(
        &request.root,
        &post_authority,
        request.project_id.as_deref(),
    )?;
    let after_pins = crate::broker_pins::gc_snapshot(&request.root, &post_authority, &post_config)?;
    if pins != after_pins {
        return Err(crate::broker_pins::pin_error(
            "broker pins changed during read-only collection preview",
        ));
    }
    let mut payload = plan.payload();
    if !stale_tmp.is_empty() {
        payload.set("tmp_cleanup", stale_tmp.payload());
    }
    payload.set("rescue_heads", rescue::payload(&rescue_plan, None));
    payload.set("sweep", JsonValue::Null);
    payload.set("consented", JsonValue::Bool(false));
    let mut lines = render::collection(&plan);
    let status = lines.pop();
    lines.extend(rescue::lines(&rescue_plan, None));
    lines.extend(stale_tmp.lines());
    lines.extend(status);
    lines.push(
        if plan.collectable.is_empty() && rescue_plan.close.is_empty() {
            "Nothing is collectable, so `ckpt gc --yes` would free nothing.".to_string()
        } else if plan.collectable.is_empty() {
            format!(
                "`ckpt gc --yes` would close {} head(s) but free no bytes yet.",
                rescue_plan.close.len()
            )
        } else {
            format!(
                "Run `ckpt gc --yes` to free those {} object(s), {} bytes.",
                plan.collectable.len(),
                checkpoint_format::parse::js_number_to_string(plan.collectable_bytes)
            )
        },
    );
    // First, so it is the first thing read: this was not a collection.
    lines.insert(
        0,
        "PREVIEW: nothing was deleted. This shows what `ckpt gc --yes` would do.".to_string(),
    );
    Ok(GcOutcome { payload, lines })
}

/// What the registry of workspaces says to a collection; this crate knows nothing
/// of it.
#[derive(Debug, Clone, Default)]
pub struct Workspaces {
    /// Heads to let go of, whatever their stamp: those of one list go together or
    /// not at all.
    pub expired: Vec<Vec<String>>,
    /// The ids of workspaces that are not known to be reclaimed. A stamp on their
    /// head does not make it a rescue that grows old.
    pub not_reclaimed: Vec<String>,
}

/// Asked at the time given (epoch milliseconds). A run that deletes asks under the
/// store lock, and once more just before it closes what is `expired`.
pub type AskWorkspaces<'a> = &'a dyn Fn(f64) -> Result<Workspaces, CheckpointError>;

/// Plan or execute one collection through the canonical store owner.
pub fn garbage_collect(request: GcRequest) -> Result<GcOutcome, CheckpointError> {
    garbage_collect_with(request, &|_| Ok(Workspaces::default()))
}

/// [`garbage_collect`] that goes by what the registry says of the workspaces. No
/// promoted or current head is closed, and none that a pin or an open restore needs.
pub fn garbage_collect_with(
    request: GcRequest,
    ask: AskWorkspaces<'_>,
) -> Result<GcOutcome, CheckpointError> {
    if !request.consented {
        let now = now_ms();
        check_clock(now)?;
        return preview(&request, ask, PlatformRootedDir::open(&request.root)?, now);
    }

    let authority = PlatformRootedDir::open(&request.root)?;
    // A store written by a broker-prototype build (archived at tag
    // `archive/prototypes-2026-11-02` in the private archive) is refused before the lock and before
    // any pending recovery; `broker_pins::gc_snapshot` refuses it again
    // under the lock.
    {
        let config =
            validate_store_config(&request.root, &authority, request.project_id.as_deref())?;
        if crate::broker_pins::requires_registry(&authority, &config)? {
            return Err(crate::broker_pins::pin_error(
                "this build cannot assess required broker pins; refusing collection",
            ));
        }
    }
    crate::seam::pause_point("gc:authority-opened-before-lock");
    let transaction_authority = authority.try_clone()?;
    with_lock_on_authority(&request.root, &authority, "gc", |_lock| {
        authority.revalidate_binding()?;
        crate::seam::pause_point("gc:lock-bound-before-mark");
        let now = now_ms();
        check_clock(now)?;
        // Validate compatibility, ownership and GC policy under the lock,
        // before even interpreting pending receipts. Recovery can publish
        // stranded content; an eventual refusal must not come after that.
        // CLI prevalidation cannot cover direct callers or replace this check.
        let config =
            validate_store_config(&request.root, &authority, request.project_id.as_deref())?;
        let root_text = request.root.display().to_string();
        let limit = config.max_rescue_heads(&root_text)?;
        let days = config.workspace_rescue_days(&root_text)?;
        // Read where it is needed (by `ask`), and refused if damaged also when it is not.
        config.removed_worktree_days(&root_text)?;
        let pins = crate::broker_pins::gc_snapshot(&request.root, &authority, &config)?;
        let store = StoreReader::from_authority(&request.root, &authority)?;
        let workspaces = ask(now)?;
        let mut rescue_plan = rescue::plan_with_pins(
            &authority,
            &store,
            limit,
            days,
            now,
            &pins.checkpoint_ids,
            &workspaces,
        )
        .map_err(rescue_cannot_assess)?;
        let pending = receipts::pending_runs(&authority)?;
        #[cfg(unix)]
        if !pending.is_empty() {
            receipts::sync_receipt_parents(&authority)?;
        }
        let salvaged_packs = receipts::recover_pending_transitions(&authority, &pending, now)?;
        // Whatever stops the mark must stop it before a head is closed and a
        // run is opened. So it is made here as the preview makes it, and only
        // for its refusals. An interrupted run is finished first: what it
        // moved aside is not where the mark looks for it.
        if !rescue_plan.close.is_empty() {
            mark_and_plan(
                &request.root,
                authority.try_clone()?,
                request.project_id.as_deref(),
                &rescue_plan.closing(),
                &pins,
                now,
            )?;
        }
        let run = receipts::new_run_id(now)?;
        receipts::assert_run_free(&authority, &run)?;
        // RESCUE HEADS ARE CLOSED BEFORE THE MARK so the mark sees the heads
        // that actually exist (see the `rescue` module doc for why).
        rescue::reconcile_pending(&authority, &pending, now)?;
        // Asked again: the mark took its time, in which a worktree can have come back,
        // and the end of an interrupted run can have changed its heads.
        if !workspaces.expired.is_empty() {
            rescue_plan.still_let_go(&workspaces.expired, &ask(now)?.expired);
        }
        let rescue_outcome = rescue::close(&authority, &store, &run, &rescue_plan, now)?;
        let MarkPlan {
            marked,
            mut plan,
            authority,
        } = mark_and_plan(
            &request.root,
            transaction_authority,
            request.project_id.as_deref(),
            &[],
            &pins,
            now,
        )?;
        crate::seam::pause_point("gc:planned-before-receipts");
        let resurrected = receipts::resurrected(&pending, &marked);
        let sweep = receipts::sweep(
            &authority,
            &request.root,
            &run,
            &mut plan,
            &resurrected,
            || now,
        )?;
        for old in &pending {
            receipts::close_pending(&authority, old, &run, now)?;
        }
        // Receipt retention runs only after the sweep and every pending run
        // are closed, so the newest finished runs it keeps include this one.
        let pruned = prune::prune(&authority, now)?;
        // Leftovers of crashed saves; housekeeping, never a failure.
        let cleaned = tmp_sweep::sweep(&authority, tmp_sweep::find(&authority, now))?;
        let mut sweep = sweep;
        sweep.set("receipt_retention", prune::payload(&pruned));
        let mut payload = plan.payload();
        payload.set(
            "rescue_heads",
            rescue::payload(&rescue_plan, Some(&rescue_outcome)),
        );
        payload.set("sweep", JsonValue::Object(sweep.clone()));
        payload.set("consented", JsonValue::Bool(true));
        if !cleaned.is_empty() {
            payload.set("tmp_cleanup", cleaned.payload());
        }
        if !salvaged_packs.is_empty() {
            payload.set("pack_salvage", JsonValue::Array(salvaged_packs.clone()));
        }
        let mut lines = render::pack_salvage(&salvaged_packs);
        lines.extend(render::collection(&plan));
        lines.extend(rescue::lines(&rescue_plan, Some(&rescue_outcome)));
        lines.extend(render::sweep(&sweep));
        lines.extend(prune::lines(&pruned));
        lines.extend(cleaned.lines());
        Ok(GcOutcome { payload, lines })
    })
}
