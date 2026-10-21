//! Phases 6 and 7 — THE HUSKS (after writes, never before) and FINALIZE
//! (the intent reaches Complete with its finish time).

use std::path::Path;

use checkpoint_format::{CheckpointError, JsonObject};

use super::{now_iso, refuse, Site};
use crate::describe::{RestoreIntent, RestorePhase};

/// The husk pass's outcome: removed dirs, and dirs kept WITH THE REASON.
pub(crate) struct HuskOutcome {
    pub(crate) removed_dirs: Vec<String>,
    pub(crate) kept_dirs: Vec<(String, String)>,
}

pub(crate) fn phase_husk_pass(
    site: &Site<'_>,
    emptied_dirs: &[String],
) -> Result<HuskOutcome, CheckpointError> {
    // ---- 3b. THE HUSKS: after writes, never before; `rmdir` cannot remove
    // a non-empty directory, so the kernel refusal IS the guard.
    site.authority.revalidate_binding().map_err(|e| {
        refuse(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    let root_real = &site.root_real;
    let mut removed_dirs = Vec::new();
    let mut kept_dirs: Vec<(String, String)> = Vec::new();
    for dir in emptied_dirs {
        // RE-RESOLVED here: containment via the walk itself; boundaries by name.
        let display = root_real.join(dir.replace('/', std::path::MAIN_SEPARATOR_STR));
        if crate::resolve::boundary_for(
            &display,
            root_real,
            site.plan.store_root_real.as_deref(),
            &site.plan.floor_paths,
        )
        .is_some()
        {
            kept_dirs.push((dir.clone(), "protected boundary".to_string()));
            continue;
        }
        match site.rooted.remove_empty_dir_no_xdev(dir) {
            Ok(()) => {
                removed_dirs.push(dir.clone());
                // PER-EFFECT GRANULARITY (adversarial-review correction):
                // the same law mid-delete carries — a kill between two
                // rmdirs leaves a resumable writing-phase intent, and the
                // resume re-runs the remaining husks.
                super::crash_point("restore:mid-husk");
            }
            Err(e) => kept_dirs.push((dir.clone(), e.code.to_string())),
        }
    }
    Ok(HuskOutcome {
        removed_dirs,
        kept_dirs,
    })
}

/// Phase 7 — FINALIZE: the intent reaches Complete with its finish time.
pub(crate) fn finalize_intent(
    control_dir: &Path,
    intent: &mut RestoreIntent,
) -> Result<(), CheckpointError> {
    intent.phase = RestorePhase::Complete;
    intent.finished_at = Some(now_iso());
    crate::describe::record_intent(control_dir, intent)
}
