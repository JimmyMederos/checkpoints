use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_restore::announce::{Announcement, Assessment};

pub(super) fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// ONE SENTENCE CARRYING THE WHOLE CONSEQUENCE (byte-exact port of
/// take-verb.mjs:367-387). The no-delete promise is IN the sentence,
/// because the reader deciding whether to type yes is reading this line.
pub(super) fn take_sentence(
    reference: &str,
    root: &Path,
    taking: usize,
    announcement: &Announcement,
) -> String {
    let overwrites = announcement.overwrite_count();
    let overwrite_bytes = announcement.overwrite_bytes();
    let writes = (announcement.creates.len() + announcement.relinks.len()) as u64;
    // BYTE-EXACT against take-verb.mjs:382-386 — one clause for both
    // create and relink counts, exactly as the oracle prints them.
    format!(
        "Taking {taking} file(s) out of \"{reference}\" into {}. \
         {writes} will be written where nothing is now and {overwrites} will OVERWRITE \
         {overwrite_bytes} bytes of content that is there today. NOTHING IS DELETED by a take. \
         The tree you have right now is rescued onto its own head BEFORE anything is written.",
        root.display()
    )
}

/// The plan as lines — take's own voice over the SAME announcement object
/// `restore-files` renders (port of take-verb.mjs:398-465). Not
/// `render_announcement`: that opens with the delete count, and for a
/// take the true value is always 0.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_take(
    reference: &str,
    root: &Path,
    selectors: &[String],
    taking: usize,
    planned_deletes: usize,
    left_alone: &[String],
    announcement: &Announcement,
    assessment: &Assessment,
) -> Vec<String> {
    let overwrites = announcement.overwrite_count();
    let overwrite_bytes = announcement.overwrite_bytes();
    let mut lines = vec![format!(
        "Taking {taking} file(s) out of \"{reference}\" into {}, matching: {}",
        root.display(),
        selectors
            .iter()
            .map(|s| if s.is_empty() {
                ".".to_string()
            } else {
                s.clone()
            })
            .collect::<Vec<_>>()
            .join(", ")
    )];
    if overwrites > 0 {
        lines.push(format!(
            "This take will DESTROY {overwrites} file(s), {overwrite_bytes} bytes:"
        ));
        lines.push(format!(
            "  OVERWRITE {overwrites} file(s), {overwrite_bytes} bytes — these paths are here already with different content, and it is REPLACED."
        ));
    } else {
        lines.push(
            "This take destroys nothing: no path it writes has content here that differs."
                .to_string(),
        );
    }
    for row in &announcement.overwrites {
        lines.push(format!(
            "  overwrite {} ({} bytes lost{}, {} bytes taken)",
            row.path,
            row.bytes_at_risk,
            if row.is_link {
                ", a link replaced by a file"
            } else {
                ""
            },
            row.new_size
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".to_string())
        ));
    }
    // THE PROMISE, MEASURED RATHER THAN ASSERTED: reads the plan's own
    // delete list, so a take that had somehow acquired one would print
    // the count instead of the promise.
    lines.push(if planned_deletes == 0 {
        format!(
            "DELETING NOTHING: {planned_deletes} file(s) will be removed. A take only ever writes the paths you named."
        )
    } else {
        format!(
            "!! {planned_deletes} file(s) would be DELETED — a take must never delete and this plan says otherwise; refusing is the only safe reading"
        )
    });
    // The other half of the promise: what it is NOT doing for you, by name.
    for row in left_alone.iter().take(10) {
        lines.push(format!(
            "-- {row} is here and NOT in that checkpoint — left alone (`restore-files` is the verb that makes a whole tree match)"
        ));
    }
    if left_alone.len() > 10 {
        lines.push(format!(
            "-- ...and {} more left alone",
            left_alone.len() - 10
        ));
    }
    for row in &announcement.blocked_writes {
        lines.push(format!(
            "!! {} is a DIRECTORY where the checkpoint records a file — this take will REFUSE rather than remove a tree",
            row.path
        ));
    }
    for row in &announcement.write_refused {
        lines.push(format!(
            "!! {} now resolves {} and will NOT be written",
            row.path,
            match &row.kind {
                checkpoint_restore::announce::RefusalKind::OutsideRoot(resolved) => {
                    format!("OUTSIDE the root ({})", resolved.display())
                }
                checkpoint_restore::announce::RefusalKind::Boundary { boundary, resolved } => {
                    format!(
                        "INSIDE a protected boundary ({boundary}) ({})",
                        resolved.display()
                    )
                }
                checkpoint_restore::announce::RefusalKind::ContentUnmeasurableButWritable(_) => {
                    "where content could not be measured".to_string()
                }
                checkpoint_restore::announce::RefusalKind::StructuralRefusal(e) => {
                    format!("where execution would refuse ({})", e.code)
                }
            }
        ));
    }
    for row in &announcement.inert_by_boundary {
        lines.push(format!(
            "-- skipped: protected boundary — {} is in the checkpoint but will NOT be written ({})",
            row.0, row.1
        ));
    }
    if let Some(override_row) = &announcement.root_override {
        // THE LOUDEST LINE — the ordinary case for this verb, because two
        // worktrees have two absolute paths by definition.
        let expected: String = override_row.expected_root_id.chars().take(12).collect();
        let actual: String = override_row.actual_root_id.chars().take(12).collect();
        lines.push(format!(
            "!! DIFFERENT ROOT: this checkpoint was captured for another directory ({expected}...) and you have accepted taking from it into {} ({actual}...).",
            root.display()
        ));
    }
    for reason in &assessment.reasons {
        lines.push(format!("!! UNUSUAL: {}", reason.1));
    }
    lines.push(format!(
        "Writing {} new file(s), {} link(s); {} already match and will not be touched.",
        announcement.creates.len(),
        announcement.relinks.len(),
        announcement.verified_count
    ));
    lines
}

/// The FULL machine contract (take-verb.mjs:151-168): sentence, from,
/// root, destructive INSIDE the consequence, the taking list, and the
/// complete measured announcement + assessment.
#[allow(clippy::too_many_arguments)]
pub(super) fn ceremony_detail(
    verb: &str,
    sentence: &str,
    reference: &str,
    root: &Path,
    taking: &[String],
    destructive: bool,
    announcement: &Announcement,
    assessment: &Assessment,
) -> Result<JsonObject, checkpoint_format::CheckpointError> {
    let announcement_obj = crate::consequence_wrap::announcement(announcement)?;
    let assessment_obj = crate::consequence_wrap::assessment(assessment)?;
    let str = |v: &str| JsonValue::Str(v.to_string());
    Ok(JsonObject::from([
        ("verb", str(verb)),
        (
            "consequence",
            JsonValue::Object(JsonObject::from([
                ("verb", str(verb)),
                ("sentence", str(sentence)),
                ("from", str(reference)),
                ("root", str(&root.display().to_string())),
                // A take with nothing to overwrite destroys nothing — and
                // it still asks: "harmless right now" is a property of
                // THIS tree at THIS instant, not of the verb.
                ("destructive", JsonValue::Bool(destructive)),
                (
                    "taking",
                    JsonValue::Array(taking.iter().map(|p| str(p)).collect()),
                ),
                ("announcement", announcement_obj),
                ("assessment", assessment_obj),
                // Capture provenance is unwired this wave (declared pin).
                ("capture_notices", JsonValue::Array(vec![])),
            ])),
        ),
        ("confirm_with", str("confirm: true (CLI: --yes)")),
        (
            "recover",
            str(&format!(
                "run `checkpoint take {reference} --dry-run -- <paths>` first — it prints the whole plan and touches nothing"
            )),
        ),
    ]))
}
