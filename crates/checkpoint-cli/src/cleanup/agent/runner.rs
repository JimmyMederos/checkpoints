//! Optional Linux command wrapper. No session expires on its own. A live
//! wrapper owns finish, even if the command tries to follow a manual hook.
use super::*;
use crate::action::Recording;
use checkpoint_fs::process::{run_supervised, SuperviseError};
use std::fs::File;
use std::io::IsTerminal;
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

fn changed() -> CliError {
    error(
        "agent/changed",
        "checkout, target or session changed. Inspect ckpt agent list",
    )
}

fn account() -> Result<PlatformRootedDir, CliError> {
    projects::open(&projects::state_dir().ok_or_else(changed)?)
}

// The kernel releases this lock even when the wrapper is killed. A leftover
// file only identifies the lock. It never grants a release by itself.
pub(super) struct Lease {
    root: PlatformRootedDir,
    name: String,
    _guard: File,
}

impl Lease {
    pub(super) fn new(id: &str) -> Result<Self, CliError> {
        let root = account()?;
        let name = format!("{id}.run");
        if !root.create_lock_file(&name)? {
            return Err(changed());
        }
        let guard = root.open_regular_file(&name)?.ok_or_else(changed)?;
        guard.try_lock().map_err(|_| changed())?;
        Ok(Self {
            root,
            name,
            _guard: guard,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.root.remove_entry(&self.name);
    }
}

pub(super) fn running(id: &str) -> Result<bool, CliError> {
    let root = account()?;
    let Some(file) = root.open_regular_file(&format!("{id}.run"))? else {
        return Ok(false);
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(super) fn ensure_stopped(id: &str) -> Result<(), CliError> {
    if running(id)? {
        return Err(error(
            "agent/running",
            "the runner owns this session until its command exits",
        ));
    }
    account()?.remove_entry(&format!("{id}.run"))?;
    Ok(())
}

impl Started {
    // A failed exec is not a handoff. Restore only records displaced by
    // this exact reservation, preserving all concurrent edits and epochs.
    fn rollback(&mut self) -> Result<(), CliError> {
        Catalog::edit(|state| {
            let i = state
                .sessions
                .iter()
                .position(|s| s.id == self.session.id && s.is_active())
                .ok_or_else(changed)?;
            state.sessions.remove(i);
            if let Some(s) = self.previous.take() {
                state.sessions.push(s);
            }
            if let Some(claim) = &self.claim {
                let i = state
                    .claims
                    .iter()
                    .position(|c| c.id == claim.id && c.released.is_none())
                    .ok_or_else(changed)?;
                state.claims.remove(i);
                if let Some(c) = self.previous_claim.take() {
                    state.claims.push(c);
                } else if claim.source == "allocated" {
                    builds::allocation::undo_empty(state, claim);
                }
            }
            Ok(())
        })
    }

    fn check_paths(&self) -> Result<(), CliError> {
        let tree = Path::new(&self.session.checkout);
        if projects::identity(tree).ok().as_ref() != Some(&self.session.identity)
            || projects::identity(&self.cwd).ok().as_ref() != Some(&self.cwd_id)
            || real_path(&self.cwd)? != self.cwd
            || project(tree)? != self.session.project
        {
            return Err(changed());
        }
        if let Some(c) = &self.claim {
            let target = Path::new(&c.path);
            if projects::identity(target).ok().as_ref() != Some(&c.identity)
                || real_path(target)? != target
            {
                return Err(changed());
            }
        }
        Ok(())
    }
}

pub(super) fn run(
    parsed: &ParsedArgs,
    out: &mut impl Write,
    mut job: Started,
    mut doc: JsonObject,
) -> Result<i32, CliError> {
    let (program, args) = parsed.rest.split_first().ok_or_else(usage)?;
    let json = parsed.flag_bool("json");
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&job.cwd)
        .env(ENV, &job.session.id);
    // Let a portable job call the very same binary without touching PATH.
    command.env_remove("CKPT_AGENT_BIN");
    if let Ok(exe) = std::env::current_exe() {
        command.env("CKPT_AGENT_BIN", exe);
    }
    if !json && job.session.source == "unregistered" {
        crate::emit::diagnostic(format_args!(
            "ckpt: Cargo target outside approved parents. Only the checkout is reserved."
        ));
    }
    if let Some(path) = &job.session.target {
        command.env("CARGO_TARGET_DIR", path);
        // Both forms can be present. An explicit assignment wins.
        command.env_remove("CARGO_BUILD_TARGET_DIR");
    }
    if let Err(e) = job.check_paths() {
        job.rollback()?;
        return Err(e);
    }
    if json {
        let stderr = match std::io::stderr().as_fd().try_clone_to_owned() {
            Ok(fd) => fd,
            Err(e) => {
                job.rollback()?;
                return Err(e.into());
            }
        };
        command.stdout(stderr);
    }
    command.env_remove("CKPT_AGENT_RECORDING");
    let root = Path::new(&job.session.checkout);
    let recording = if parsed.flag_bool("record") {
        let capture = match Recording::start(root, &job.session.id) {
            Ok(capture) => capture,
            Err(e) => {
                job.rollback()?;
                return Err(e);
            }
        };
        if let Err(e) = job.check_paths() {
            let cancelled = capture.cancel(root);
            job.rollback()?;
            cancelled?;
            return Err(e);
        }
        command.env("CKPT_AGENT_RECORDING", capture.id());
        doc.set("recorded_action", capture.id().into());
        if std::io::stderr().is_terminal() {
            crate::emit::diagnostic(format_args!(
                "ckpt: saved before action {}. Exclusions apply, including Git metadata and .env. Local saves are unencrypted.",
                capture.id()
            ));
        }
        Some(capture)
    } else {
        doc.set("recorded_action", Value::Null);
        if std::io::stderr().is_terminal() {
            crate::emit::diagnostic(format_args!(
                "ckpt: reservation only. The runner saves no files. For recording, review ckpt action preview first."
            ));
        }
        None
    };
    let (status, drained) = match run_supervised(&mut command) {
        Ok(result) => result,
        Err(SuperviseError::BeforeSpawn(e)) => {
            let cancelled = recording.map(|capture| capture.cancel(root)).transpose();
            job.rollback()?;
            cancelled?;
            return Err(error(
                "agent/spawn",
                format!("could not launch the command ({e}). Reservation rolled back"),
            ));
        }
        Err(SuperviseError::Wait(e)) => {
            return Err(error(
                "agent/wait",
                format!(
                    "could not confirm exit ({e}). Session {} remains active",
                    job.session.id
                ),
            ))
        }
    };
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    let mut pending = if !drained {
        Some("a background process may still be running")
    } else if status.signal().is_some() {
        Some("the command ended by signal")
    } else if job.check_paths().is_err() {
        Some("the checkout or build directory changed")
    } else {
        None
    };
    if let Some(capture) = recording {
        if capture.finish(root, code, pending) {
            crate::emit::diagnostic(format_args!(
                "ckpt: final save unconfirmed. Inspect ckpt action history before finishing."
            ));
            pending.get_or_insert("action capture is pending");
        } else if job.check_paths().is_err() {
            pending = Some("the checkout or build directory changed");
        }
    }
    if pending.is_none() {
        // A catalog write can fail even after publication. Keep the child's
        // status and report the last known session until release is confirmed.
        match finish(&job.session.id, job.lease.as_ref()) {
            Ok(session) => job.session = session,
            Err(_) => pending = Some("could not confirm session release in the catalog"),
        }
    }
    drop(job.lease.take());
    if let Some(why) = pending {
        crate::emit::diagnostic(format_args!(
            "ckpt: {why}. Check ckpt agent status {} before finishing.",
            job.session.id
        ));
    }
    if json {
        doc.set("exit_code", i64::from(code).into());
        doc.set("release_pending", pending.is_some().into());
        doc.set("pending_reason", pending.map_or(Value::Null, Value::from));
        handoff::completion(
            &job.session,
            job.check_paths().is_ok(),
            &mut doc,
            &mut Vec::new(),
        );
        emit(parsed, &doc.into(), &[], out)?;
    } else if std::io::stderr().is_terminal() {
        handoff::terminal(&job.session, job.check_paths().is_ok(), code);
    }
    Ok(code)
}
