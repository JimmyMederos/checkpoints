//! checkpoint-recover — the independent recovery executable (CLI half).
//!
//! Usage:
//!
//! ```text
//! checkpoint-recover <store-root> [--dest <dir>]
//! ```
//!
//! Default is report mode: read-only, JSON on stdout. With `--dest` the
//! recovered store is also written into a new empty destination directory.
//! Exit codes: 0 intact / reconstruction complete, 1 damaged / partial,
//! 3 cannot-tell, 2 usage or destination refusal.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::StdRootedDir;
use checkpoint_recover::reconstruct::{execute_reconstruction, ReconstructAuthority};
use checkpoint_recover::report::{assess, render_json};

fn usage() -> String {
    "usage: checkpoint-recover <store-root> [--dest <dir>]\n  report mode (default) is read-only; --dest reconstructs into a NEW empty directory".to_string()
}

fn error_json(code: &str, message: &str) -> String {
    let mut doc = JsonObject::new();
    doc.set("tool", JsonValue::from("checkpoint-recover"));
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
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dest" => match args.next() {
                Some(value) => dest = Some(PathBuf::from(value)),
                None => {
                    eprintln!("--dest needs a directory");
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
    let root = match StdRootedDir::open(&store) {
        Ok(root) => root,
        Err(error) => {
            print!("{}", error_json(error.code, &error.message));
            return ExitCode::from(3);
        }
    };

    let mut report = assess(&root, &store);

    if let Some(dest) = dest {
        if let Err(message) = assert_dest_is_not_source(&store, &dest) {
            print!("{}", error_json("recover/dest-inside-source", &message));
            return ExitCode::from(2);
        }
        let authority =
            match ReconstructAuthority::<checkpoint_fs::backend::std_impl::StdDir>::acquire(&dest) {
                Ok(authority) => authority,
                Err(error) => {
                    print!("{}", error_json(error.code, &error.message));
                    return ExitCode::from(2);
                }
            };
        match execute_reconstruction(&report.reconstruction, &root, &authority) {
            Ok(receipt) => report.receipt = Some(receipt),
            Err(error) => {
                print!("{}", error_json(error.code, &error.message));
                return ExitCode::from(2);
            }
        }
    }

    print!("{}", render_json(&report));

    match report.verdict {
        checkpoint_recover::verdict::Verdict::Intact => ExitCode::SUCCESS,
        checkpoint_recover::verdict::Verdict::Damaged => ExitCode::from(1),
        checkpoint_recover::verdict::Verdict::CannotTell => ExitCode::from(3),
    }
}
