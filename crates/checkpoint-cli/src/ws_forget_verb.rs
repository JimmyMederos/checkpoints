//! `ckpt ws forget`: a copy of a project drops its records of the workspaces that
//! are the first project's (HAZARDS H199).
//!
//! ```text
//! ckpt ws forget <workspace> [--yes] [--store <dir>] [--json]
//! ckpt ws forget --all-foreign [--yes] [--store <dir>] [--json]
//! ```
//!
//! Only shows what it would do, unless `--yes`. Exit 0 when that is done or shown.
//! One workspace that is not another project's is a refusal: 1 for this project's
//! own, 3 when it cannot be told. `--all-foreign` goes on past those, and exits 3
//! when there was one that cannot be told. The `--json` document is specified on
//! [`json`].

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_reconcile::restore_command::preview_in_store_empty_dir;
use checkpoint_workspace::reclaim::describe_forget;
use checkpoint_workspace::registry::{split_rescue, KeptHead, Owner, Record, Registry};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::{resolve_store, CliError};
use crate::ws_registry_verbs::{public_record, REGISTRY_VIEW_SCHEMA};

/// A record that is another project's, and what this store has of it besides.
struct Foreign {
    record: Record,
    other: PathBuf,
    kept: Result<Vec<KeptHead>, String>,
}

/// What `--all-foreign` left alone, and why.
struct Passed {
    what: String,
    id: Option<String>,
    why: CheckpointError,
}

fn usage(message: &str, got: &str) -> CliError {
    refusal(
        "cli/usage",
        message,
        JsonObject::from([("got", JsonValue::from(got))]),
    )
    .into()
}

pub(crate) fn cmd_ws_forget(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let all = parsed.flag_bool("all-foreign");
    let yes = parsed.flag_bool("yes") && !parsed.flag_bool("dry-run");
    let named: Vec<&str> = parsed.positional[1..]
        .iter()
        .chain(&parsed.rest)
        .map(String::as_str)
        .collect();
    if all && !named.is_empty() {
        return Err(usage(
            "ws forget --all-foreign takes no workspace: it is every one of another project",
            &named.join(" "),
        ));
    }
    if !all && named.len() != 1 {
        return Err(usage(
            "ws forget takes exactly one workspace, a name or an id, or --all-foreign",
            &named.join(" "),
        ));
    }
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let days = opened
        .config
        .workspace_rescue_days(&opened.root.to_string_lossy())?;
    let look = |record: Record, other: PathBuf| Foreign {
        kept: registry.kept_here(&record, days),
        record,
        other,
    };

    let mut found = Vec::new();
    let mut passed = Vec::new();
    let mut own = 0;
    if all {
        let listing = registry.list()?;
        let owners = registry.owners(&listing.records);
        for (record, owner) in listing.records.into_iter().zip(owners) {
            if owner == Owner::Ours {
                own += 1;
                continue;
            }
            match registry.forgettable_by(&record, owner) {
                Ok(other) => found.push(look(record, other)),
                Err(why) => passed.push(Passed::one(&record, why)),
            }
        }
        for damaged in listing.damaged {
            passed.push(Passed {
                why: refusal(
                    "ws/cannot-tell",
                    format!("the record cannot be read: {}", damaged.reason),
                    JsonObject::from([("file", JsonValue::from(damaged.file.as_str()))]),
                ),
                what: damaged.file,
                id: None,
            });
        }
    } else {
        // By a name or an id only: the path is the other project's folder, and
        // what it leads to does not matter here.
        let record = registry.resolve_name_or_id(named[0])?;
        let other = registry.forgettable(&record)?;
        found.push(look(record, other));
    }

    let tried = found.len();
    if yes {
        let mut done = Vec::new();
        for foreign in found {
            match registry.forget(&foreign.record.workspace_id) {
                Ok((record, other)) => done.push(Foreign {
                    record,
                    other,
                    ..foreign
                }),
                Err(why) if all => passed.push(Passed::one(&foreign.record, why)),
                Err(why) => return Err(why.into()),
            }
        }
        found = done;
    }

    let exit = passed.iter().map(Passed::exit).max().unwrap_or(0);
    emit(
        parsed,
        &json(&opened.root, &found, &passed, yes),
        &lines(&opened.root, &found, &passed, own, yes, all, tried),
        stdout,
    )?;
    Ok(exit)
}

impl Passed {
    fn one(record: &Record, why: CheckpointError) -> Passed {
        Passed {
            what: format!("{} ({})", record.name, record.workspace_id),
            id: Some(record.workspace_id.clone()),
            why,
        }
    }

    /// One that became this project's, or was dropped by another run meanwhile, is
    /// no failure.
    fn exit(&self) -> i32 {
        match self.why.code {
            "ws/own-workspace" | "ws/no-such-workspace" => 0,
            code => crate::refusal::exit_code_for(code),
        }
    }
}

/// The `ws forget --json` document (schema 1):
///
/// ```text
/// { "schema": 1, "action": "would_forget" | "forgotten", "store": "<store dir>",
///   "workspaces": [ {
///       "workspace": { <registry record without marker_nonce> },
///       "other_store": "<store dir>",       // the project that has it
///       "kept": [ { "head": "...", "checkpoint": "<id>",
///                   "gc_closes_at": "<iso>" | null } ]  // null: gc never does
///             | null,                       // what is kept cannot be read
///       "kept_unread": "<why>"?,
///       // only where the rescue is in several checkpoints of the rescue head, and
///       // the head alone is the last part: all of them, oldest first (empty: an
///       // older ckpt did not note which), and what to do, with the `ckpt log` of them
///       "split_rescue": { "checkpoints": [ "<id>" ], "said": "..." }?
///     } ],
///   "passed_over": [ { "workspace_id": "..." | null, "what": "...",
///                      "code": "...", "message": "..." } ] }
/// ```
fn json(store: &Path, found: &[Foreign], passed: &[Passed], yes: bool) -> JsonValue {
    let text = |text: &str| JsonValue::from(text);
    let path = |path: &Path| JsonValue::from(path.to_string_lossy().as_ref());
    let workspaces = found.iter().map(|foreign| {
        let mut row = JsonObject::from([
            (
                "workspace",
                JsonValue::Object(public_record(&foreign.record)),
            ),
            ("other_store", path(&foreign.other)),
        ]);
        match &foreign.kept {
            Ok(kept) => {
                let kept = kept.iter().map(|head| {
                    let until = head.gc_closes_at.as_deref();
                    JsonValue::Object(JsonObject::from([
                        ("head", text(&head.head)),
                        ("checkpoint", text(&head.checkpoint)),
                        ("gc_closes_at", until.map_or(JsonValue::Null, text)),
                    ]))
                });
                row.set("kept", JsonValue::Array(kept.collect()));
            }
            Err(why) => {
                row.set("kept", JsonValue::Null);
                row.set("kept_unread", text(why));
            }
        }
        let head = foreign.record.rescue_head.as_deref();
        if let Some((parts, head)) = split_rescue(&foreign.record).zip(head) {
            let ids = parts.checkpoints.iter().map(|id| text(id));
            row.set(
                "split_rescue",
                JsonValue::Object(JsonObject::from([
                    ("checkpoints", JsonValue::Array(ids.collect())),
                    ("said", text(&parts.said(store, head))),
                ])),
            );
        }
        JsonValue::Object(row)
    });
    let passed = passed.iter().map(|passed| {
        JsonValue::Object(JsonObject::from([
            (
                "workspace_id",
                passed.id.as_deref().map_or(JsonValue::Null, text),
            ),
            ("what", text(&passed.what)),
            ("code", text(passed.why.code)),
            ("message", text(&passed.why.message)),
        ]))
    });
    let action = if yes { "forgotten" } else { "would_forget" };
    JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(REGISTRY_VIEW_SCHEMA)),
        ("action", text(action)),
        ("store", path(store)),
        ("workspaces", JsonValue::Array(workspaces.collect())),
        ("passed_over", JsonValue::Array(passed.collect())),
    ]))
}

fn lines(
    store: &Path,
    found: &[Foreign],
    passed: &[Passed],
    own: usize,
    yes: bool,
    all: bool,
    tried: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    if found.is_empty() && tried > 0 {
        lines.push(format!(
            "nothing was forgotten: {tried} record(s) of other projects could not be dropped now"
        ));
    } else if found.is_empty() && all {
        lines.push(format!(
            "nothing to forget: no record in {} is known to be another project's",
            store.display()
        ));
    }
    for Foreign {
        record,
        other,
        kept,
    } in found
    {
        let (name, id) = (&record.name, &record.workspace_id);
        lines.push(format!(
            "{} {name} ({id}, {}), a workspace of the project whose store is {}",
            if yes { "forgot" } else { "would forget" },
            record.state,
            other.display()
        ));
        lines.push(format!("  path  {}: not touched", record.path));
        match kept {
            Ok(kept) if kept.is_empty() => {
                lines.push("  kept  nothing of it was saved in this store".to_string());
            }
            Ok(kept) => {
                for head in kept {
                    let short = head.checkpoint.get(..12).unwrap_or(&head.checkpoint);
                    lines.push(format!(
                        "  kept  checkpoint {short} on head {} in this store: {}",
                        head.head,
                        preview_in_store_empty_dir(store, &head.head)
                    ));
                    if let Some(parts) = split_rescue(record)
                        .filter(|_| record.rescue_head.as_deref() == Some(head.head.as_str()))
                    {
                        lines.push(format!("        {}", parts.said(store, &head.head)));
                    }
                    lines.push(match &head.gc_closes_at {
                        Some(at) => format!(
                            "        `ckpt gc` takes it from {at} on, as it would with the record"
                        ),
                        None => "        `ckpt gc` keeps it until that head is deleted, as it \
                                 would with the record"
                            .to_string(),
                    });
                }
            }
            Err(why) => lines.push(format!(
                "  kept  what this store has saved of it cannot be read ({why}); it is not changed"
            )),
        }
    }
    for passed in passed {
        lines.push(format!(
            "left alone: {}: {}",
            passed.what, passed.why.message
        ));
    }
    if own > 0 {
        lines.push(format!("{own} workspace(s) of this project's own stay"));
    }
    if !yes && !found.is_empty() {
        let selector = (!all).then(|| found[0].record.workspace_id.as_str());
        let flags: &[&str] = if all {
            &["--all-foreign", "--yes"]
        } else {
            &["--yes"]
        };
        let how = describe_forget(store, selector, flags, |code| {
            format!("{code} drops the record(s) from this store, no more")
        });
        lines.push(format!("Nothing was changed. {how}"));
    }
    lines
}
