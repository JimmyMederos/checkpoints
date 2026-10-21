//! `ckpt upgrade [--store <dir>] [--repack] [--dry-run]`: argv and
//! presentation over [`checkpoint_store::upgrade_store`], which owns the
//! locking, ordering and durability.

use std::io::Write;

use checkpoint_format::JsonValue;
use checkpoint_store::{upgrade_store, UpgradeOutcome, UpgradeRequest};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};

pub(crate) fn cmd_upgrade(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let opened = resolve_store(parsed)?;
    let outcome = upgrade_store(&UpgradeRequest {
        root: opened.root,
        repack: parsed.flag_bool("repack"),
        dry_run: parsed.flag_bool("dry-run"),
    })?;
    emit(
        parsed,
        &JsonValue::Object(outcome.payload()),
        &lines(&outcome),
        stdout,
    )?;
    // Damage found on the way is not success, even though nothing was lost:
    // those objects were left exactly where they were.
    Ok(i32::from(!outcome.objects.damaged.is_empty()))
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

fn lines(outcome: &UpgradeOutcome) -> Vec<String> {
    let objects = &outcome.objects;
    let mut out = Vec::new();
    if outcome.dry_run {
        out.push("dry run: nothing was written".to_string());
    }
    out.push(match (outcome.dry_run, outcome.schema_rewritten) {
        (true, true) => format!(
            "store is schema {}; would rewrite store.json to schema {}. Older ckpt binaries \
             refuse a schema {} store.",
            outcome.from_schema, outcome.to_schema, outcome.to_schema
        ),
        (false, true) => format!(
            "store.json rewritten: schema {} -> {}. Older ckpt binaries now refuse this store.",
            outcome.from_schema, outcome.to_schema
        ),
        (_, false) => format!("store is already schema {}", outcome.to_schema),
    });
    if outcome.repack_requested {
        let size = bytes(objects.small_bytes as f64);
        if outcome.dry_run {
            out.push(format!(
                "would move {} ({size}) into packs; {} of 1 MiB or more stay loose",
                plural(objects.small, "loose object"),
                objects.large
            ));
        } else if objects.small == 0 {
            out.push("no small loose objects to move".to_string());
        } else {
            out.push(format!(
                "moved {} ({size}) into {}, read each back and re-hashed it, then removed {}; \
                 {} of 1 MiB or more stay loose",
                plural(objects.repacked, "loose object"),
                plural(objects.packs.len(), "pack"),
                plural(objects.removed, "loose file"),
                objects.large
            ));
        }
    } else if !outcome.dry_run && !outcome.schema_rewritten {
        out.push("nothing to do (add --repack to move small loose objects into packs)".to_string());
    } else {
        out.push(
            "small loose objects were left as they are (add --repack to pack them)".to_string(),
        );
    }
    if !objects.damaged.is_empty() {
        let shown: Vec<&str> = objects.damaged.iter().take(5).map(String::as_str).collect();
        out.push(format!(
            "!! {} did not hash to its name and was left where it is: {}{}; run `ckpt verify`",
            plural(objects.damaged.len(), "object"),
            shown.join(", "),
            if objects.damaged.len() > shown.len() {
                ", ..."
            } else {
                ""
            }
        ));
    }
    if !objects.unrecognised.is_empty() {
        out.push(format!(
            "-- {} under objects/ {} not an object and {} left alone",
            objects.unrecognised.len(),
            if objects.unrecognised.len() == 1 {
                "is"
            } else {
                "are"
            },
            if objects.unrecognised.len() == 1 {
                "was"
            } else {
                "were"
            },
        ));
    }
    out
}
