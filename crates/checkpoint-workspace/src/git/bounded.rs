//! Running a program that may never answer: with a deadline, and with a bound on
//! what is held of its output.

use std::process::{Command, Stdio};

/// How long `systemctl` (a session's scope) or `sudo` (`--sudo-scan`) may
/// take before it is killed and the answer is "cannot tell": seconds,
/// default 30. A hang would otherwise hold the stale-run lock and stall
/// every later run.
pub const SUBPROCESS_TIMEOUT_ENV: &str = "CKPT_SUBPROCESS_TIMEOUT_SECS";
const SUBPROCESS_TIMEOUT_DEFAULT_SECS: u64 = 30;
pub(crate) fn subprocess_timeout_secs() -> u64 {
    std::env::var(SUBPROCESS_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(SUBPROCESS_TIMEOUT_DEFAULT_SECS)
}

/// What is kept of what a program says on stderr.
const MOST_OF_STDERR: u64 = 1 << 20;

/// Why [`output_within`] has no output.
pub(crate) enum Bounded {
    /// The program could not be started.
    Spawn(std::io::Error),
    /// Waiting on it failed.
    Wait(String),
    /// It did not finish within `seconds` and was killed.
    TimedOut { seconds: u64 },
    /// It wrote more than `most` bytes and was killed.
    TooMuch { most: u64 },
}

impl Bounded {
    /// Why, for a person; `program` names what was run.
    pub(crate) fn reason(&self, program: &str) -> String {
        match self {
            Bounded::Spawn(err) => format!("{program} could not be run: {err}"),
            Bounded::Wait(message) => format!("waiting on {program} failed: {message}"),
            Bounded::TooMuch { most } => {
                format!("{program} wrote more than the {most} bytes that are read of it")
            }
            Bounded::TimedOut { seconds } => format!(
                "{program} did not answer within {seconds} s and was stopped (set \
                 {SUBPROCESS_TIMEOUT_ENV} to allow longer)"
            ),
        }
    }
}

/// Run `command` to completion with a deadline, collecting its output (the
/// caller sets its stdin). A program that does not finish within `seconds`
/// is killed with everything it started, and this returns at once: a
/// question nobody answers is never waited on for good. Used for every
/// program the workspace code asks something (git, systemctl, sudo).
pub(crate) fn output_within(
    command: &mut Command,
    seconds: u64,
) -> Result<std::process::Output, Bounded> {
    output_bounded(command, seconds, None, None)
}

/// [`output_within`], writing `input` to the program's stdin (on a thread), and
/// stopping it once it has written more than `most` bytes to its output, when
/// these are given.
pub(crate) fn output_bounded(
    command: &mut Command,
    seconds: u64,
    input: Option<Vec<u8>>,
    most: Option<u64>,
) -> Result<std::process::Output, Bounded> {
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, Ordering};
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    // Its own process group (Unix), so that the whole tree it starts (git's
    // filters and hooks, say) can be killed when the deadline passes. A
    // grandchild that outlives a killed program keeps its pipes open.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(Bounded::Spawn)?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            use std::io::Write as _;
            let _ = stdin.write_all(&input);
        });
    }
    // Drain both pipes on threads so a chatty program cannot block on a full
    // pipe while this waits for it.
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let too_much = std::sync::Arc::new(AtomicBool::new(false));
    let over = too_much.clone();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let limit = most.map_or(u64::MAX, |most| most.saturating_add(1));
            let _ = pipe.take(limit).read_to_end(&mut buf);
            over.store(
                most.is_some_and(|most| buf.len() as u64 > most),
                Ordering::SeqCst,
            );
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            // The rest is read, so that nothing waits, and not kept.
            let _ = pipe.take(MOST_OF_STDERR).read_to_end(&mut buf);
            let _ = std::io::copy(pipe, &mut std::io::sink());
        }
        buf
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    // Polled, starting fine and backing off to 10 ms: most git calls finish
    // in a few milliseconds, and a fixed 10 ms step added up to that much
    // to every one of them.
    let mut step = std::time::Duration::from_micros(250);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let over = too_much.load(Ordering::SeqCst);
                if over || std::time::Instant::now() >= deadline {
                    kill_tree(&mut child);
                    // Reaped if it went; not waited for if it did not (a
                    // program running as another account, such as sudo, may
                    // refuse the signal).
                    let reap_by = std::time::Instant::now() + std::time::Duration::from_secs(1);
                    while matches!(child.try_wait(), Ok(None))
                        && std::time::Instant::now() < reap_by
                    {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    // The reader threads end when every holder of the pipes
                    // is gone; they are NOT waited for here, because a holder
                    // that escaped the kill must not hold this call hostage.
                    drop((out_thread, err_thread));
                    return Err(match most {
                        Some(most) if over => Bounded::TooMuch { most },
                        _ => Bounded::TimedOut { seconds },
                    });
                }
                std::thread::sleep(step);
                step = (step * 2).min(std::time::Duration::from_millis(10));
            }
            Err(err) => return Err(Bounded::Wait(err.to_string())),
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    if let Some(most) = most.filter(|most| stdout.len() as u64 > *most) {
        return Err(Bounded::TooMuch { most });
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr: err_thread.join().unwrap_or_default(),
    })
}

/// Kill a program and everything it started. Unix: the process group (it was
/// put in its own, see [`output_within`]), through the `kill` utility since
/// this crate takes no unsafe and no libc. Windows: `taskkill /T`, which
/// walks the tree. The direct child is killed regardless.
fn kill_tree(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}
