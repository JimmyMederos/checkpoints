//! Windows: the command in a job object that this process holds and is not a
//! member of (DESIGN §6, docs/HAZARDS.md W63 to W66).
//!
//! The session is live while this process runs (`session.runner`, with the
//! boot it runs in). The job kills what is left in it when its one handle
//! closes, so when this process ends, however it ends, nothing of the session
//! runs any more, and the next look reads it as ended.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::windows_job::{self, ConsoleEvent, JobChild};
use checkpoint_workspace::registry::{Record, Registry};
use checkpoint_workspace::session;

use crate::args::ParsedArgs;
use crate::store::CliError;

use super::{earlier_session_ended, run_failed, said_ended};

/// What a job that was told to end is given to empty.
const SETTLE: Duration = Duration::from_secs(10);
/// The budget of a console close. Windows ends this process 5 s after it
/// tells it of a closed console (later for a logoff or a shutdown). The one
/// thread that records after a close gives the job at most `CLOSE_SETTLE` to
/// empty and the store lock at most `CLOSE_LOCK_WAIT`, then makes one durable
/// write: about 4 s at worst. The thread that waits for it (the main thread
/// in `finish`, or the handler while the main thread records) waits up to
/// `HANDOVER`, longer than Windows ever waits, so neither returns, and so
/// ends the process, while the other is writing: Windows' own end of the
/// process is the only bound on the work.
const CLOSE_SETTLE: Duration = Duration::from_secs(2);
const CLOSE_LOCK_WAIT: Duration = Duration::from_millis(1500);
const HANDOVER: Duration = Duration::from_secs(25);
/// The exit code of a process ended by Ctrl-C.
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;

/// The Windows half of `ws run`: `record`'s tree is its own and it is this
/// project's. Everything that can refuse does so before the session is
/// recorded: nothing is recorded for a command that does not start.
pub(super) fn run(
    parsed: &ParsedArgs,
    store: &Path,
    registry: &Registry,
    record: &Record,
    wait: bool,
) -> Result<i32, CliError> {
    if let Some(refused) = registry.not_ready_to_run(record) {
        return Err(refused.into());
    }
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
    let tree = Path::new(&record.path);
    let name = &parsed.rest[0];
    let program = match find_program(
        name,
        tree,
        std::env::var_os("PATH"),
        std::env::var_os("PATHEXT"),
    ) {
        Found::Program(program) => program,
        Found::Nothing => {
            return Ok(did_not_start(
                record,
                127,
                &format!("{name}: command not found"),
            ))
        }
        Found::NotRunnable(path) => {
            return Ok(did_not_start(
                record,
                126,
                &format!(
                    "{name}: {} is not a program Windows starts (only .exe and .com are)",
                    path.display()
                ),
            ))
        }
        Found::Batch(path) => return Err(batch_refused(&record.name, name, &path).into()),
        Found::DriveRelative => {
            return Err(super::super::usage(
                "the command names a file relative to a drive's current folder (such as \
                 E:tool.exe), which ws run does not guess: give its full path, or one relative \
                 to the workspace (.\\tool.exe)",
                name.clone(),
            ))
        }
    };
    if let Some(why) = too_long(&program, tree) {
        return Err(refusal(
            "ws/run-unsupported",
            format!("{why}; nothing was recorded"),
            JsonObject::from([("program", JsonValue::from(program.display().to_string()))]),
        )
        .into());
    }
    let run = Arc::new(Run {
        phase: Mutex::new(Phase::Before),
        changed: Condvar::new(),
        store: store.to_path_buf(),
        workspace_id: record.workspace_id.clone(),
        unit: unit.clone(),
        released_before: record.released_at.clone(),
    });
    // From here until the guard drops, Ctrl-C goes to the command once it
    // runs, and a closed console ends the session (or takes back its
    // beginning) before Windows ends this process.
    let handler = {
        let run = Arc::clone(&run);
        Arc::new(move |event| run.on_console_event(event))
    };
    let held = match windows_job::hold_console_events(handler) {
        Ok(held) => Some(held),
        Err(err) => {
            crate::emit::diagnostic(format_args!(
                "ckpt: {}: console events could not be held ({err}): Ctrl-C or a closed console \
                 ends ckpt along with the command, and the session is read as ended once ckpt \
                 has exited",
                record.name
            ));
            None
        }
    };
    let outcome = run.go(
        registry,
        record,
        Started {
            runner,
            boot,
            ended,
            program,
            args: parsed.rest[1..].iter().map(OsString::from).collect(),
            wait,
        },
    );
    run.finish();
    drop(held);
    outcome
}

/// What the run is given once everything that can refuse has passed.
struct Started {
    runner: String,
    boot: String,
    ended: Option<String>,
    program: PathBuf,
    args: Vec<OsString>,
    wait: bool,
}

/// Where the run stands. The main thread and the console's handler (a
/// thread Windows starts) each move it on under the lock, so exactly one of
/// them starts the command and exactly one records the session's end.
#[derive(Debug)]
enum Phase {
    /// Nothing recorded yet: a console event ends ckpt as it would have.
    Before,
    /// The main thread is recording the session. A Ctrl-C is kept for when
    /// it has (`interrupted`); a closed console makes the handler wait. Then
    /// the main thread takes the beginning back itself, so the record is
    /// never written after it was taken back.
    Recording { interrupted: bool },
    /// The command runs in the job.
    Running(Arc<JobChild>),
    /// The command returned (or never started): the main thread ends what is
    /// left and records it. A closed console only ends the job and waits.
    Finishing(Option<Arc<JobChild>>),
    /// A closed console. While the command runs, the handler took over: it
    /// ends the job and records the end, and the main thread starts and
    /// records nothing more. While the session was being recorded, the
    /// handler waits for the main thread to take the beginning back.
    Closing,
    /// All recorded.
    Done,
}

struct Run {
    phase: Mutex<Phase>,
    changed: Condvar,
    store: PathBuf,
    workspace_id: String,
    unit: String,
    released_before: Option<String>,
}

impl Run {
    fn phase(&self) -> MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Wait (at most `limit`) while the phase is `Closing` or `Finishing`.
    fn wait_until_done<'a>(
        &'a self,
        mut phase: MutexGuard<'a, Phase>,
        limit: Duration,
    ) -> MutexGuard<'a, Phase> {
        let deadline = Instant::now() + limit;
        while matches!(*phase, Phase::Closing | Phase::Finishing(_)) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            phase = self
                .changed
                .wait_timeout(phase, left)
                .unwrap_or_else(|poison| poison.into_inner())
                .0;
        }
        phase
    }

    fn set(&self, mut phase: MutexGuard<'_, Phase>, to: Phase) {
        *phase = to;
        self.changed.notify_all();
    }

    /// The main thread is done: once a handler that took over has finished
    /// recording (bounded), nothing more is done by either.
    fn finish(&self) {
        let phase = self.phase();
        let phase = if matches!(*phase, Phase::Closing) {
            self.wait_until_done(phase, HANDOVER)
        } else {
            phase
        };
        self.set(phase, Phase::Done);
    }

    /// The main thread, from recording the session to recording its end.
    fn go(&self, registry: &Registry, record: &Record, started: Started) -> Result<i32, CliError> {
        let tree = Path::new(&record.path);
        {
            let mut phase = self.phase();
            if !matches!(*phase, Phase::Before) {
                // A console event came first: ckpt is ending, nothing recorded.
                return Ok(STATUS_CONTROL_C_EXIT as i32);
            }
            *phase = Phase::Recording { interrupted: false };
        }
        let begun = registry.begin_session_in(
            &record.workspace_id,
            &self.unit,
            Some(started.runner),
            Some(started.boot),
            started.ended.as_deref(),
        );
        let args: Vec<&OsStr> = started.args.iter().map(OsString::as_os_str).collect();
        let job = {
            let mut phase = self.phase();
            let told = !matches!(*phase, Phase::Recording { interrupted: false });
            let closing = matches!(*phase, Phase::Closing);
            if let Err(err) = begun {
                self.set(phase, Phase::Done);
                return Err(err.into());
            }
            if told {
                drop(phase);
                self.take_back(registry, record, closing);
                return Ok(STATUS_CONTROL_C_EXIT as i32);
            }
            match windows_job::spawn_in_job(&started.program, &args, tree) {
                Ok(job) => {
                    let job = Arc::new(job);
                    *phase = Phase::Running(Arc::clone(&job));
                    job
                }
                Err(err) => {
                    *phase = Phase::Finishing(None);
                    drop(phase);
                    return self.not_started(registry, record, &started.program, &err);
                }
            }
        };
        let code = job.wait(None).map_err(|err| {
            run_failed(format!(
                "waiting for the command failed ({err}); the session in {} is still recorded, \
                 and is read as ended once ckpt has exited",
                self.unit
            ))
        })?;
        let code = code.unwrap_or(1);
        {
            let mut phase = self.phase();
            if matches!(*phase, Phase::Closing) {
                // The console closed: its handler ends the job and records.
                return Ok(code as i32);
            }
            *phase = Phase::Finishing(Some(Arc::clone(&job)));
        }
        if started.wait {
            wait_for_the_rest(&job, &record.name);
        }
        end_what_is_left(&job, &record.name);
        if job.active_processes().is_ok_and(|n| n == 0) {
            said_ended(
                &record.name,
                registry.end_session(&record.workspace_id, &self.unit)?,
            );
        } else {
            // Recorded as it is: this process ends next, which closes the
            // job, and the next look reads the session as ended.
            crate::emit::diagnostic(format_args!(
                "ckpt: {}: processes of the session did not end within {} s; the session in \
                 {} is still recorded, and is read as ended once ckpt has exited",
                record.name,
                SETTLE.as_secs(),
                self.unit
            ));
        }
        // An exit code is a u32 on Windows; one such as 0xC000013A (ended by
        // Ctrl-C) is passed on as it is.
        Ok(code as i32)
    }

    /// A Ctrl-C or a closed console while the session was being recorded:
    /// take its beginning back now that it is, then let the handler go
    /// (Ctrl-C: ckpt exits as Ctrl-C ends a program).
    fn take_back(&self, registry: &Registry, record: &Record, closing: bool) {
        let _wait = closing.then(|| checkpoint_store::set_lock_wait(Some(CLOSE_LOCK_WAIT)));
        if let Err(err) = registry.abandon_session(
            &record.workspace_id,
            &self.unit,
            self.released_before.clone(),
        ) {
            crate::emit::diagnostic(format_args!(
                "ckpt: {}: interrupted before the command started; the session in {} could not \
                 be taken back ({}) and is read as ended once ckpt has exited",
                record.name, self.unit, err.message
            ));
        }
        self.set(self.phase(), Phase::Done);
    }

    /// `CreateProcess` refused: take the session's beginning back.
    fn not_started(
        &self,
        registry: &Registry,
        record: &Record,
        program: &Path,
        err: &std::io::Error,
    ) -> Result<i32, CliError> {
        registry.abandon_session(
            &record.workspace_id,
            &self.unit,
            self.released_before.clone(),
        )?;
        let shown = program.display();
        let code = match err.raw_os_error() {
            // Not found, path not found: gone since it was found.
            Some(2 | 3) => 127,
            // Not a valid program, another machine's, access denied.
            Some(5 | 193 | 216) => 126,
            _ => {
                return Err(run_failed(format!(
                    "{shown} could not be started: {err}; nothing was recorded"
                )))
            }
        };
        crate::emit::diagnostic(format_args!(
            "ckpt ws run: {shown}: {err}\nckpt: {}: the command did not start; the previous \
             release state was restored",
            record.name
        ));
        Ok(code)
    }

    /// A console event, on the thread Windows started for it. Returns
    /// whether this process goes on (Ctrl-C, Ctrl-Break); after a close,
    /// logoff or shutdown it never does.
    fn on_console_event(&self, event: ConsoleEvent) -> bool {
        let mut phase = self.phase();
        match (&*phase, event) {
            // The command's (it shares the console), or a `--wait` to stop.
            (Phase::Running(_) | Phase::Finishing(_) | Phase::Done, ConsoleEvent::Interrupt) => {
                true
            }
            (Phase::Done, ConsoleEvent::Close) => false,
            (Phase::Before, _) => {
                // Nothing recorded, and nothing will be: ckpt ends as it would
                // have.
                self.set(phase, Phase::Done);
                false
            }
            (Phase::Recording { .. }, ConsoleEvent::Interrupt) => {
                // Taken back, and acted on, once the session is recorded.
                *phase = Phase::Recording { interrupted: true };
                true
            }
            (Phase::Recording { .. }, ConsoleEvent::Close) => {
                // The main thread takes the beginning back once it is
                // recorded; Windows ends this process after that (or after
                // 5 s, before anything was written).
                *phase = Phase::Closing;
                self.changed.notify_all();
                drop(self.wait_until_done(phase, HANDOVER));
                false
            }
            (Phase::Running(job), ConsoleEvent::Close) => {
                let job = Arc::clone(job);
                self.set(phase, Phase::Closing);
                self.closing(&job);
                false
            }
            (Phase::Finishing(job), ConsoleEvent::Close) => {
                // The main thread records; ending the job hurries it on.
                if let Some(job) = job {
                    let _ = job.terminate(1);
                }
                drop(self.wait_until_done(phase, HANDOVER));
                false
            }
            (Phase::Closing, _) => {
                drop(self.wait_until_done(phase, HANDOVER));
                false
            }
        }
    }

    /// The handler's part once it took over from a running command: end
    /// the job and record the session's end. The store lock is waited for
    /// briefly (`HANDOVER` gives the budget): Windows ends this process soon,
    /// and an end not recorded is still read as one once it has.
    fn closing(&self, job: &JobChild) {
        let _wait = checkpoint_store::set_lock_wait(Some(CLOSE_LOCK_WAIT));
        let _ = job.terminate(1);
        if settled(job, CLOSE_SETTLE) {
            let _ = Registry::open(&self.store).end_session(&self.workspace_id, &self.unit);
        }
        self.set(self.phase(), Phase::Done);
    }
}

/// Refused before anything was recorded: say so, and pass on `code`.
fn did_not_start(record: &Record, code: i32, why: &str) -> i32 {
    crate::emit::diagnostic(format_args!(
        "ckpt ws run: {why}\nckpt: {}: the command did not start; nothing was recorded",
        record.name
    ));
    code
}

/// `CreateProcess` takes neither a program nor a folder longer than
/// `MAX_PATH` (ckpt does not declare itself long-path aware): refused before
/// anything is recorded, naming which and how long.
fn too_long(program: &Path, tree: &Path) -> Option<String> {
    /// `MAX_PATH`, its terminating NUL included.
    const MAX_PATH: usize = 260;
    let units = |path: &Path| path.as_os_str().encode_wide().count();
    // The program: at most MAX_PATH - 1 characters.
    if units(program) >= MAX_PATH {
        return Some(format!(
            "{} is {} characters long; Windows starts a program from a path of at most {}",
            program.display(),
            units(program),
            MAX_PATH - 1
        ));
    }
    // The folder: at most MAX_PATH - 2, room left for the `\` Windows adds.
    let folder = tree.as_os_str().to_string_lossy();
    let folder = folder.strip_suffix(['\\', '/']).unwrap_or(&folder);
    let length = folder.encode_utf16().count();
    if length > MAX_PATH - 2 {
        return Some(format!(
            "the workspace's folder {} is {length} characters long; Windows starts a program in \
             a folder of at most {}",
            tree.display(),
            MAX_PATH - 2
        ));
    }
    None
}

/// `--wait`: until the job is empty, or a Ctrl-C after the command returned.
fn wait_for_the_rest(job: &JobChild, name: &str) {
    let interrupts = windows_job::console_interrupts();
    let mut told = false;
    loop {
        match job.active_processes() {
            Ok(0) | Err(_) => return,
            Ok(listed) if !told => {
                // The job may still list the command, which has returned.
                let left = job.running().map_or(listed as usize, |pids| pids.len());
                if left > 0 {
                    told = true;
                    crate::emit::diagnostic(format_args!(
                        "ckpt: {name}: waiting for {left} process(es) the command left running \
                         (Ctrl-C ends them)"
                    ));
                }
            }
            Ok(_) => {}
        }
        if windows_job::console_interrupts() != interrupts {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Name what still runs in the job, end the job whatever that says, and wait
/// (bounded) for it to empty.
fn end_what_is_left(job: &JobChild, name: &str) {
    let left = job.running().unwrap_or_default();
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
    /// `E:tool.exe`: relative to a drive's current folder, refused.
    DriveRelative,
    Nothing,
}

/// The extensions `cmd.exe` tries when `PATHEXT` is not set.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";
/// Extensions a name may end in whatever `PATHEXT` says: what Windows
/// starts, and what is refused by name.
const ALWAYS_KNOWN: [&str; 4] = [".exe", ".com", ".bat", ".cmd"];

/// Find `name` as `cmd.exe` would, but said out loud (D6).
///
/// - A name with a folder in it (`\`, `/`, or a drive and a root) is that
///   file, relative to the tree. A drive with no root after it (`E:tool`)
///   names a file relative to that drive's current folder: refused.
/// - A bare name is looked for in each ABSOLUTE folder of `PATH` in order:
///   never in the tree, nor in ckpt's own folder, nor through a relative
///   entry such as `.` (a program an agent wrote must not stand in for one
///   of the system's).
/// - A `:` anywhere but after a drive letter names a stream of a file, not a
///   program: nothing is found.
/// - A name whose extension is in `PATHEXT` (or is `.exe`, `.com`, `.bat`,
///   `.cmd`) is taken as it is; any other is tried with each extension of
///   `PATHEXT` in order (its default when it lists none). The first file
///   found decides.
fn find_program(
    name: &str,
    tree: &Path,
    path: Option<OsString>,
    pathext: Option<OsString>,
) -> Found {
    if name.is_empty() || name.contains('\0') {
        return Found::Nothing;
    }
    let as_path = Path::new(name);
    let prefixed = matches!(as_path.components().next(), Some(Component::Prefix(_)));
    if prefixed && !as_path.has_root() {
        return Found::DriveRelative;
    }
    let streams = as_path.components().any(
        |part| matches!(part, Component::Normal(part) if part.to_string_lossy().contains(':')),
    );
    if streams {
        return Found::Nothing;
    }
    let mut extensions: Vec<String> = pathext
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default()
        .split(';')
        .map(|ext| ext.trim().to_ascii_lowercase())
        .filter(|ext| ext.starts_with('.') && ext.len() > 1)
        .collect();
    if extensions.is_empty() {
        extensions = DEFAULT_PATHEXT
            .split(';')
            .map(str::to_ascii_lowercase)
            .collect();
    }
    let has_folder = prefixed || as_path.has_root() || name.contains(['\\', '/']);
    let bases: Vec<PathBuf> = if has_folder {
        vec![tree.join(name)]
    } else {
        let path = path.unwrap_or_default();
        std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .collect()
    };
    let known = as_path
        .extension()
        .and_then(OsStr::to_str)
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .is_some_and(|ext| extensions.contains(&ext) || ALWAYS_KNOWN.contains(&ext.as_str()));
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
#[path = "windows_tests.rs"]
mod tests;
