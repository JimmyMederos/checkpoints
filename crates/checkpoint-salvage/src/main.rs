//! checkpoint-salvage — store salvage/reconstruction executable (CLI half).
//!
//! "Independent" is scoped: this crate shares
//! `checkpoint-format` (identity bytes) and `checkpoint-fs` (containment)
//! by justification, derives store semantics on its own, and is drilled
//! against the conformance corpus — it is not yet platform/fault-independent
//! recovery evidence.
//!
//! Usage:
//!
//! ```text
//! checkpoint-salvage <store-root> [--dest <dir>] [--budget <role>=<bytes>]...
//! ```
//!
//! Default is report mode: read-only, JSON on stdout. With `--dest` the
//! recovered store is also written into a new empty destination directory.
//! A reconstruction succeeds only when its receipt is COMPLETE — every
//! planned member published and copy-time reverified; an incomplete receipt
//! exits 1 whatever the scan verdict, with each unpublished/changed member
//! named in `receipt.incomplete_reasons`. Exit codes: 0 intact /
//! reconstruction complete, 1 damaged / partial / incomplete, 3
//! cannot-tell, 2 usage or destination refusal.
//!
//! Budgets: every member class reads under a CALIBRATED role budget
//! (checkpoint-fs `budget.rs`). A valid historical member over the default
//! is admitted by an explicit operator raise of that ONE named role:
//! `--budget record=16MiB` (repeatable, comma-lists accepted) or
//! `CHECKPOINT_RS_BUDGET_OVERRIDES="record=16MiB"`. A refusal over budget
//! names this path in its detail. Overrides raise; they never lower and
//! never disable the budget system.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_salvage::reconstruct::{execute_reconstruction_with, ReconstructAuthority};
use checkpoint_salvage::report::{assess_with, exit_code, render_json};

fn usage() -> String {
    "usage: checkpoint-salvage <store-root> [--dest <dir>] [--budget <role>=<bytes>]...\n  report mode (default) is read-only; --dest reconstructs into a NEW empty directory\n  --budget raises ONE named role budget (e.g. --budget record=16MiB); CHECKPOINT_RS_BUDGET_OVERRIDES accepts the same spec".to_string()
}

fn error_json(code: &str, message: &str) -> String {
    let mut doc = JsonObject::new();
    doc.set("tool", JsonValue::from("checkpoint-salvage"));
    doc.set(
        "error",
        JsonValue::Object(JsonObject::from([
            ("code", JsonValue::from(code)),
            ("message", JsonValue::from(message)),
        ])),
    );
    let mut text = checkpoint_format::stringify_json(&JsonValue::Object(doc))
        .unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    text
}

/// The destination must not be the source or inside it (a reconstruction
/// written under the source root would be scanned as store content, and a
/// reconstruction over the source root is the one thing this tool must
/// never do). Compared on canonicalized absolute paths.
fn assert_dest_is_not_source(source: &Path, dest: &Path) -> Result<(), String> {
    let source =
        std::fs::canonicalize(source).map_err(|e| format!("cannot resolve the store root: {e}"))?;
    // dest may not exist yet; canonicalize its parent and append the name.
    let dest_abs = if dest.exists() {
        std::fs::canonicalize(dest).map_err(|e| format!("cannot resolve the destination: {e}"))?
    } else {
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let resolved_parent = std::fs::canonicalize(parent)
            .map_err(|e| format!("cannot resolve the destination's parent: {e}"))?;
        resolved_parent.join(dest.file_name().ok_or("the destination has no name")?)
    };
    if dest_abs == source || dest_abs.starts_with(&source) {
        return Err(
            "recover/dest-inside-source: the destination is the source store or inside it"
                .to_string(),
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut store: Option<PathBuf> = None;
    let mut dest: Option<PathBuf> = None;
    let mut budget_specs: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dest" => match args.next() {
                Some(value) => dest = Some(PathBuf::from(value)),
                None => {
                    eprintln!("--dest needs a directory");
                    return ExitCode::from(2);
                }
            },
            "--budget" => match args.next() {
                Some(value) => budget_specs.push(value),
                None => {
                    eprintln!("--budget needs role=bytes (e.g. --budget record=16MiB)");
                    return ExitCode::from(2);
                }
            },
            "--help" | "-h" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            _ if arg.starts_with("--") => {
                eprintln!("unknown flag {arg}\n{}", usage());
                return ExitCode::from(2);
            }
            _ => {
                if store.is_some() {
                    eprintln!("too many operands\n{}", usage());
                    return ExitCode::from(2);
                }
                store = Some(PathBuf::from(arg));
            }
        }
    }
    let Some(store) = store else {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    };

    // macOS (stage 1a): reconstruction writes a tree, which waits on one
    // APFS Unicode-normalization and case policy. Refused before the store
    // is read at all; the assessment alone (no --dest) only reads, and runs.
    if cfg!(target_os = "macos") && dest.is_some() {
        print!(
            "{}",
            error_json(
                "recover/unsupported-on-macos",
                "reconstructing files with --dest is not supported on macOS yet (APFS \
                 treats names that differ only in case or Unicode normalization as one). \
                 Nothing was written; run without --dest for the assessment, and \
                 reconstruct on Linux for now."
            )
        );
        return ExitCode::from(1);
    }

    // Operator budget policy: the environment supplies the base, each
    // `--budget` raises one named role on top. A malformed spec — env or
    // flag — is a loud typed refusal, never a silently ignored instruction.
    let policy = match BudgetPolicy::from_env() {
        Ok(policy) => policy,
        Err(error) => {
            print!("{}", error_json(error.code, &error.message));
            return ExitCode::from(2);
        }
    };
    let mut policy = policy;
    for spec in &budget_specs {
        match BudgetPolicy::parse(spec) {
            Ok(parsed) => {
                for role in checkpoint_fs::ByteBudget::POLICY_ROLES {
                    if let Some(bytes) = parsed.override_for(role) {
                        policy = policy.with_override(role, bytes);
                    }
                }
            }
            Err(error) => {
                print!("{}", error_json(error.code, &error.message));
                return ExitCode::from(2);
            }
        }
    }

    // Containment acquisition: the root handle is opened once and every
    // subsequent access is component-by-component beneath it (C2/R1). An
    // absent root is NOT a store answer — it is a usage-class fact.
    if !store.exists() {
        print!(
            "{}",
            error_json(
                "recover/store-root-absent",
                &format!("{} does not exist", store.display())
            )
        );
        return ExitCode::from(2);
    }
    let root = match PlatformRootedDir::open(&store) {
        Ok(root) => root,
        Err(error) => {
            print!("{}", error_json(error.code, &error.message));
            return ExitCode::from(3);
        }
    };

    let mut report = assess_with(&root, &store, &policy);

    if let Some(dest) = dest {
        if let Err(message) = assert_dest_is_not_source(&store, &dest) {
            print!("{}", error_json("recover/dest-inside-source", &message));
            return ExitCode::from(2);
        }
        let authority = match ReconstructAuthority::<checkpoint_fs::PlatformDir>::acquire(&dest) {
            Ok(authority) => authority,
            Err(error) => {
                print!("{}", error_json(error.code, &error.message));
                return ExitCode::from(2);
            }
        };
        match execute_reconstruction_with(&report.reconstruction, &root, &authority, &policy) {
            Ok(receipt) => report.receipt = Some(receipt),
            Err(error) => {
                print!("{}", error_json(error.code, &error.message));
                return ExitCode::from(2);
            }
        }
    }

    print!("{}", render_json(&report));

    ExitCode::from(exit_code(&report))
}
