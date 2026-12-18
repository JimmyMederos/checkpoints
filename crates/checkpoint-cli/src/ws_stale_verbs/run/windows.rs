//! Windows: the command in a job object that this process holds and is not a
//! member of (DESIGN §6, docs/HAZARDS.md W63 to W66).
//!
//! The session is live while this process runs (`session.runner`, with the
//! boot it runs in). The job kills what is left in it when its one handle
//! closes, so when this process ends, however it ends, nothing of the session
//! runs any more, and the next look reads it as ended.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::windows_job::{self, JobChild};
use checkpoint_workspace::registry::{Record, Registry};
use checkpoint_workspace::session;

use crate::args::ParsedArgs;
use crate::store::CliError;

use super::{earlier_session_ended, run_failed};

/// What a job that was told to end is given to empty.
const SETTLE: Duration = Duration::from_secs(10);

/// The Windows half of `ws run`: `record`'s tree is its own and it is this
/// project's; `begin_session` refuses one that is not ready.
pub(super) fn run(
    parsed: &ParsedArgs,
    store: &Path,
    registry: &Registry,
    record: &Record,
    wait: bool,
) -> Result<i32, CliError> {
    let ended = earlier_session_ended(record)?;
    let unit = session::new_unit(&record.workspace_id)?;
    let runner = session::own_identity().ok_or_else(|| {
        refusal(
            "ws/run-unsupported",
            "ws run could not read its own process's creation time",
            JsonObject::new(),
        )
    })?;
    let boot = session::own_boot().ok_or_else(|| {
        refusal(
            "ws/run-unsupported",
            "ws run could not read this machine's installation id or boot, without which a \
             later look could not tell whether the session ended",
            JsonObject::new(),
        )
    })?;
    let released_before = record.released_at.clone();
    // Ctrl-C is the command's from here on; a closed console ends the session
    // (or takes back its beginning) before Windows ends this process.
    let slot: Arc<Mutex<Option<Arc<JobChild>>>> = Arc::new(Mutex::new(None));
    let closing = {
        let (slot, store) = (Arc::clone(&slot), store.to_path_buf());
        let (id, unit, before) = (
            record.workspace_id.clone(),
            unit.clone(),
            released_before.clone(),
        );
        Box::new(move || on_close(&slot, &store, &id, &unit, before.clone()))
    };
    let _ = windows_job::hold_console_events(closing);
    registry.begin_session_in(
        &record.workspace_id,
        &unit,
        Some(runner),
        Some(boot),
        ended.as_deref(),
    )?;
    let not_started = |code: i32, why: String| -> Result<i32, CliError> {
        registry.abandon_session(&record.workspace_id, &unit, released_before.clone())?;
        crate::emit::diagnostic(format_args!(
            "ckpt ws run: {why}\nckpt: {}: the command did not start; the previous release \
             state was restored",
            record.name
        ));
        Ok(code)
    };
    let tree = Path::new(&record.path);
    let name = &parsed.rest[0];
    let program = match find_program(
        name,
        tree,
        std::env::var_os("PATH"),
        std::env::var_os("PATHEXT"),
    ) {
        Found::Program(program) => program,
        Found::Nothing => return not_started(127, format!("{name}: command not found")),
        Found::NotRunnable(path) => {
            return not_started(
                126,
                format!(
                    "{name}: {} is not a program Windows starts (only .exe and .com are)",
                    path.display()
                ),
            )
        }
        Found::Batch(path) => {
            registry.abandon_session(&record.workspace_id, &unit, released_before.clone())?;
            return Err(batch_refused(&record.name, name, &path).into());
        }
    };
    let args: Vec<&OsStr> = parsed.rest[1..].iter().map(OsStr::new).collect();
    let job = {
        // The console's close waits for this: it finds the job or nothing.
        let mut held = slot.lock().unwrap_or_else(|poison| poison.into_inner());
        match windows_job::spawn_in_job(&program, &args, tree) {
            Ok(job) => {
                let job = Arc::new(job);
                *held = Some(Arc::clone(&job));
                job
            }
            Err(err) => {
                drop(held);
                let shown = program.display();
                return match err.raw_os_error() {
                    // Not found, path not found: gone since it was found.
                    Some(2 | 3) => not_started(127, format!("{shown}: {err}")),
                    // Not a valid program, another machine's, access denied.
                    Some(5 | 193 | 216) => not_started(126, format!("{shown}: {err}")),
                    _ => {
                        registry.abandon_session(
                            &record.workspace_id,
                            &unit,
                            released_before.clone(),
                        )?;
                        Err(run_failed(format!(
                            "{shown} could not be started: {err}; nothing was recorded"
                        )))
                    }
                };
            }
        }
    };
    let code = job.wait(None).map_err(|err| {
        run_failed(format!(
            "waiting for the command failed ({err}); the session in {unit} is still recorded"
        ))
    })?;
    let code = code.unwrap_or(1);
    if wait {
        wait_for_the_rest(&job, &record.name);
    }
    end_what_is_left(&job, &record.name);
    if job.active_processes().is_ok_and(|n| n == 0) {
        if registry.end_session(&record.workspace_id, &unit)? {
            crate::emit::diagnostic(format_args!(
                "ckpt: {} released: its session ended",
                record.name
            ));
        }
    } else {
        // Recorded as it is: this process ends next, which closes the job,
        // and the next look reads the session as ended.
        crate::emit::diagnostic(format_args!(
            "ckpt: {}: processes of the session did not end within {} s; the session in {unit} \
             is still recorded, and is read as ended once ckpt has exited",
            record.name,
            SETTLE.as_secs()
        ));
    }
    // An exit code is a u32 on Windows; one such as 0xC000013A (ended by
    // Ctrl-C) is passed on as it is.
    Ok(code as i32)
}

/// The console is closing, the user logging off or Windows shutting down:
/// this process is ended next. End the job and record the session's end, or,
/// before there is a job, take back the session's beginning.
fn on_close(
    slot: &Mutex<Option<Arc<JobChild>>>,
    store: &Path,
    workspace_id: &str,
    unit: &str,
    released_before: Option<String>,
) {
    let job = slot
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    let registry = Registry::open(store);
    match job {
        Some(job) => {
            let _ = job.terminate(1);
            if settled(&job, Duration::from_secs(2)) {
                let _ = registry.end_session(workspace_id, unit);
            }
        }
        // No-op unless the session was begun.
        None => {
            let _ = registry.abandon_session(workspace_id, unit, released_before);
        }
    }
}

/// `--wait`: until the job is empty, or a Ctrl-C after the command returned.
fn wait_for_the_rest(job: &JobChild, name: &str) {
    let interrupts = windows_job::console_interrupts();
    let mut told = false;
    loop {
        match job.active_processes() {
            Ok(0) | Err(_) => return,
            Ok(n) if !told => {
                told = true;
                crate::emit::diagnostic(format_args!(
                    "ckpt: {name}: waiting for {n} process(es) the command left running \
                     (Ctrl-C ends them)"
                ));
            }
            Ok(_) => {}
        }
        if windows_job::console_interrupts() != interrupts {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Name what is still in the job, end it, and wait (bounded) for it to empty.
fn end_what_is_left(job: &JobChild, name: &str) {
    let left = job.process_ids().unwrap_or_default();
    if !left.is_empty() {
        let names = windows_job::process_names(&left);
        let listed: Vec<String> = left
            .iter()
            .map(|pid| match names.get(pid) {
                Some(program) => format!("{program} ({pid})"),
                None => format!("process {pid}"),
            })
            .collect();
        crate::emit::diagnostic(format_args!(
            "ckpt: {name}: ending {} process(es) the command left running: {}",
            left.len(),
            listed.join(", ")
        ));
    }
    let _ = job.terminate(1);
    settled(job, SETTLE);
}

/// Wait up to `limit` for the job to hold no process.
fn settled(job: &JobChild, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        match job.active_processes() {
            Ok(0) => return true,
            Ok(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => return false,
        }
    }
}

fn batch_refused(workspace: &str, name: &str, path: &Path) -> checkpoint_format::CheckpointError {
    refusal(
        "ws/run-unsupported",
        format!(
            "{name} is a batch file ({}): ws run does not hand arguments to cmd.exe, which \
             reads them by rules of its own (CVE-2024-24576). To take that on yourself: \
             ckpt ws run {workspace} -- cmd /c {name} ...; nothing was recorded",
            path.display()
        ),
        JsonObject::from([("program", JsonValue::from(path.display().to_string()))]),
    )
}

/// What the command's name stands for.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// An `.exe` or `.com`.
    Program(PathBuf),
    /// A `.bat` or `.cmd`: refused (D6).
    Batch(PathBuf),
    /// A file of another kind, which `CreateProcess` does not start.
    NotRunnable(PathBuf),
    Nothing,
}

/// The extensions `cmd.exe` tries when `PATHEXT` is not set.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";

/// Find `name` as `cmd.exe` would, but said out loud (D6): a name with a
/// folder in it (`\`, `/` or a drive) is that file, relative to the tree; a
/// bare name is looked for in each folder of `PATH` in order, never in the
/// tree itself (a program an agent wrote there must not stand in for one of
/// the system's). A name whose extension is in `PATHEXT` is taken as it is;
/// any other is tried with each extension of `PATHEXT` in order. The first
/// file found decides.
fn find_program(
    name: &str,
    tree: &Path,
    path: Option<OsString>,
    pathext: Option<OsString>,
) -> Found {
    if name.is_empty() || name.contains('\0') {
        return Found::Nothing;
    }
    let pathext = pathext
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PATHEXT.to_string());
    let extensions: Vec<String> = pathext
        .split(';')
        .map(|ext| ext.trim().to_ascii_lowercase())
        .filter(|ext| ext.starts_with('.') && ext.len() > 1)
        .collect();
    let has_folder = name.contains(['\\', '/']) || Path::new(name).is_absolute();
    let has_drive = name.len() >= 2 && name.as_bytes()[1] == b':';
    let bases: Vec<PathBuf> = if has_folder || has_drive {
        vec![tree.join(name)]
    } else {
        let path = path.unwrap_or_default();
        std::env::split_paths(&path)
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| tree.join(dir).join(name))
            .collect()
    };
    let known = Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .is_some_and(|ext| extensions.contains(&ext));
    for base in bases {
        let candidates: Vec<PathBuf> = if known {
            vec![base]
        } else {
            extensions
                .iter()
                .map(|ext| {
                    let mut with = base.clone().into_os_string();
                    with.push(ext);
                    PathBuf::from(with)
                })
                .collect()
        };
        for candidate in candidates {
            // A look at a folder of PATH or the tree: metadata opens nothing
            // that a lease could make wait.
            if !std::fs::metadata(&candidate).is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            let ext = candidate
                .extension()
                .and_then(OsStr::to_str)
                .map(str::to_ascii_lowercase);
            return match ext.as_deref() {
                Some("exe" | "com") => Found::Program(candidate),
                Some("bat" | "cmd") => Found::Batch(candidate),
                _ => Found::NotRunnable(candidate),
            };
        }
    }
    Found::Nothing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    #[test]
    fn a_program_is_found_as_cmd_finds_it_and_batch_files_are_named() {
        let base = std::env::temp_dir().join(format!("ckpt-find-program-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (tree, first, second) = (base.join("tree"), base.join("one"), base.join("two"));
        touch(&first.join("tool.cmd"));
        touch(&second.join("tool.exe"));
        touch(&first.join("other.exe"));
        touch(&first.join("other.bat"));
        touch(&first.join("script.ps1"));
        touch(&tree.join("planted.exe"));
        touch(&tree.join("bin").join("mine.exe"));
        let path = std::env::join_paths([&first, &second]).unwrap();
        let find = |name: &str| find_program(name, &tree, Some(path.clone()), None);
        // The first folder of PATH decides: tool.cmd before tool.exe.
        assert_eq!(find("tool"), Found::Batch(first.join("tool.cmd")));
        // In one folder PATHEXT's order: .EXE before .BAT.
        assert_eq!(find("other"), Found::Program(first.join("other.exe")));
        assert_eq!(find("OTHER.BAT"), Found::Batch(first.join("OTHER.BAT")));
        assert_eq!(find("tool.exe"), Found::Program(second.join("tool.exe")));
        // A .ps1 is not in PATHEXT: tried as script.ps1.exe and so on.
        assert_eq!(find("script.ps1"), Found::Nothing);
        let with_ps1 = Some(OsString::from(".EXE;.PS1"));
        assert_eq!(
            find_program("script", &tree, Some(path.clone()), with_ps1),
            Found::NotRunnable(first.join("script.ps1"))
        );
        // Never the tree for a bare name; a name with a folder is the tree's.
        assert_eq!(find("planted"), Found::Nothing);
        assert_eq!(
            find(r".\planted"),
            Found::Program(tree.join(r".\planted.exe"))
        );
        assert_eq!(find("bin/mine"), Found::Program(tree.join("bin/mine.exe")));
        let absolute = first.join("other.exe");
        assert_eq!(
            find(absolute.to_str().unwrap()),
            Found::Program(absolute.clone())
        );
        assert_eq!(find(""), Found::Nothing);
        assert_eq!(find("missing"), Found::Nothing);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
