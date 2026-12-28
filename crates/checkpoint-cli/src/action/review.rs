use super::*;
use checkpoint_format::{hash_canonical, shell_quote};
use checkpoint_verbs::action;

pub(super) fn reverse(
    vault: &Vault,
    root: &Path,
    log: &mut History,
    p: &ParsedArgs,
    out: &mut impl Write,
) -> Result<i32, CliError> {
    log.idle()?;
    let direction = p.positional[0].as_str();
    let redo = direction == "redo";
    let mut row = log.get(&p.positional[1])?.clone();
    let (before, after) = if redo {
        (row.after()?, row.before.as_str())
    } else {
        (row.before.as_str(), row.after()?)
    };
    vault.check(root)?;
    capture::check_policy(root, &row.policy)?;
    let paths = p.rest.iter().map(String::as_str).collect::<Vec<_>>();
    let mut review = action::reverse(&vault.store, root, before, after, &paths, None)?;
    if let Some(target) = row.target() {
        for item in &mut review.rows {
            // real-path: compare exact, validated Linux manifest keys. An alias
            // must never expand the set a tool call can undo.
            if item.path != target {
                item.state = "outside";
            }
        }
    }
    if redo {
        if paths.iter().any(|path| !row.undone.contains(*path)) {
            return Err(fail(
                "action/not-undone",
                "Redo can only apply files undone by this action.",
            ));
        }
        review.rows.retain(|r| row.undone.contains(&r.path));
    }
    let eligible = !paths.is_empty()
        && review.rows.len() == paths.len()
        && review.rows.iter().all(|r| r.state == "ready");
    // The engine binds files and root. Also bind the receipt and direction:
    // a token must not survive an undo/redo cycle, even with identical bytes.
    let token = hash_canonical(&Value::Array(vec![
        "action/approval/v1".into(),
        row.id.clone().into(),
        direction.into(),
        row.revision.into(),
        review.selection.clone().into(),
    ]))?;
    if let Some(pick) = p.flag("pick") {
        if !eligible || token != pick {
            return Err(fail(
                "action/changed",
                "Approval or files changed. Preview the same paths again.",
            ));
        }
        vault.check(root)?;
        capture::check_policy(root, &row.policy)?;
        let mut pending = false;
        review = action::reverse_with(
            &vault.store,
            root,
            before,
            after,
            &paths,
            Some(action::Approval {
                selection: &review.selection,
                confirm_unusual: p.flag_bool("confirm-unusual"),
            }),
            || {
                log.replace(vault, row.reversing(&paths, direction)).map_err(|e| match e {
                    CliError::Checkpoint(err) => err,
                    CliError::History(_) => checkpoint_format::error::refusal(
                        "action/receipt",
                        "Could not confirm the reversal receipt. Inspect action history before retrying.",
                        JsonObject::new(),
                    ),
                })?;
                pending = true;
                Ok(())
            },
        ).map_err(|mut e| {
            if pending {
                e.message.push_str(&format!(
                    " A reversal receipt is pending. Inspect action history and run action finish {} once writers stop.",
                    row.id,
                ));
            }
            e
        })?;
        checkpoint_format::seam::crash_point("action:applied-receipt-pending");
        for item in &review.rows {
            if redo {
                row.undone.remove(&item.path);
            } else {
                row.undone.insert(item.path.clone());
            }
        }
        row.revision += 1;
        log.replace(vault,row.clone()).map_err(|_|fail(
            "action/receipt",
            "Files changed but recording the reversal could not be confirmed. Inspect history. Both saved copies are available with action recover.",
        ))?;
    }
    let mut lines = vec![format!(
        "{} {} {}",
        if review.applied { "Applied" } else { "Preview" },
        direction,
        row.id
    )];
    let mut rows = Vec::new();
    for item in &review.rows {
        lines.push(format!(
            "  {}  {}  {:?}",
            if review.applied {
                "applied"
            } else {
                item.state
            },
            item.change,
            item.path
        ));
        rows.push(Value::from(JsonObject::from([
            ("path", item.path.clone().into()),
            ("change", item.change.into()),
            ("state", item.state.into()),
        ])));
    }
    if !review.applied {
        lines.push("Check the diff for concurrent edits. Stop writers before applying.".into());
        if eligible {
            let extra = if let Some(reason) = &review.unusual {
                lines.push(format!("Large removal in this selection: {reason}. Only add --confirm-unusual if you approve these deletions."));
                " --confirm-unusual"
            } else {
                ""
            };
            let args = paths
                .iter()
                .map(|s| shell_quote(s))
                .collect::<Vec<_>>()
                .join(" ");
            if !paths.iter().any(|s| s.chars().any(char::is_control))
                && !text(root)?.chars().any(char::is_control)
            {
                lines.push(format!(
                    "ckpt action {direction} {} --root {} --pick {token} --yes{extra} -- {args}",
                    row.id,
                    shell_quote(text(root)?)
                ));
            } else {
                lines.push(format!("Selection for these exact paths: {token}"));
            }
        } else if !rows.is_empty() {
            lines.push("Preview only ready files by listing exact paths after --. Use action recover for a separate copy.".into());
        } else {
            lines.push("Nothing to review.".into());
        }
    }
    let doc = JsonObject::from([
        ("id", row.id.into()),
        ("direction", direction.into()),
        ("applied", review.applied.into()),
        (
            "requires_confirm_unusual",
            (eligible && !review.applied && review.unusual.is_some()).into(),
        ),
        (
            "unusual_reason",
            review.unusual.map(Value::from).unwrap_or(Value::Null),
        ),
        (
            "selection",
            if eligible && !review.applied {
                token.into()
            } else {
                Value::Null
            },
        ),
        ("rows", Value::Array(rows)),
    ]);
    emit(p, &doc.into(), &lines, out)?;
    Ok(0)
}
