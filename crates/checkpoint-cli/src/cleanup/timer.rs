//! One timer per account, independent of the per-project protection timers.
//! It can refresh the report only. Nothing in the report is permission to act.
use super::*;
use crate::protect_timer::{on_path, quoted, setting, systemd, this_ckpt, units};
use checkpoint_format::{sha256_hex, CheckpointError};
use checkpoint_fs::{ByteBudget, Existing, PlatformRootedDir, PublishOptions};
use checkpoint_workspace::session::user_systemd;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};

const SERVICE: &str = "ckpt-cleanup.service";
const TIMER: &str = "ckpt-cleanup.timer";
const FILES: [&str; 2] = [SERVICE, TIMER];
const MAX: ByteBudget = ByteBudget::custom("cleanup unit", 65536);

fn failed(why: impl std::fmt::Display) -> CliError {
    let why = format!("cannot configure the systemd user timer ({why})");
    error(
        "cleanup/no-timer",
        format!("{why}. Run ckpt cleanup scan to refresh manually"),
    )
}

fn texts(sudo: bool) -> Result<[String; 2], CliError> {
    let safe =
        |path: &Path| setting(path).map_err(|_| failed(format!("invalid unit path {path:?}")));
    let exe = safe(&this_ckpt().map_err(|_| failed("cannot locate this ckpt"))?)?;
    if exe.contains(['$', '"', '\'', '\\']) {
        return Err(failed(
            "ckpt path contains a dollar sign, quote or backslash",
        ));
    }
    let dir = crate::projects::state_dir().ok_or_else(|| failed("no state directory"))?;
    let state = safe(dir.parent().expect("state directory has a parent"))?;
    let git = on_path("git")
        .find(|p| p.metadata().is_ok_and(|m| m.mode() & 0o111 != 0))
        .ok_or_else(|| failed("no executable git in PATH"))?;
    let bin = safe(git.parent().expect("git is an absolute path"))?;
    let service = format!(
        "[Unit]\nDescription=Refresh Checkpoints worktree inventory\n\n\
         [Service]\nType=oneshot\nUMask=0077\n\
         Environment={} {} CKPT_SUDO_SCAN={}\n\
         ExecStart={} cleanup scan --json\nSuccessExitStatus=3\n\
         Nice=19\nCPUQuota=50%\nIOSchedulingClass=idle\nIOWeight=10\n\
         TimeoutStartSec=1h\nStandardOutput=null\nStandardError=journal\n",
        quoted(&format!("XDG_STATE_HOME={state}")),
        quoted(&format!("PATH={bin}:/usr/local/bin:/usr/bin:/bin")),
        u8::from(sudo),
        quoted(&exe),
    );
    let timer = "[Unit]\nDescription=Refresh Checkpoints worktree inventory periodically\n\n\
                 [Timer]\nOnActiveSec=1min\nOnUnitInactiveSec=30min\nAccuracySec=15s\n\n\
                 [Install]\nWantedBy=timers.target\n";
    let seal = |name: &str, body: &str| {
        format!(
            "# ckpt cleanup --auto {name} {}\n{body}",
            sha256_hex(body.as_bytes())
        )
    };
    Ok([seal(SERVICE, &service), seal(TIMER, timer)])
}

fn edited(name: &str) -> CheckpointError {
    refusal(
        "cleanup/timer-edited",
        format!("{name} changed. Move the edited file aside before retrying"),
        JsonObject::new(),
    )
}

/// Read both files under the directory lock before replacing either one.
/// A symlink, unreadable file or changed checksum stops the operation.
fn read(root: &PlatformRootedDir, name: &str) -> Result<Option<String>, CliError> {
    let Some(bytes) = root.read_file_bounded(name, MAX)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes).map_err(|_| edited(name))?;
    let (header, body) = text.split_once('\n').ok_or_else(|| edited(name))?;
    if header
        != format!(
            "# ckpt cleanup --auto {name} {}",
            sha256_hex(body.as_bytes())
        )
    {
        return Err(edited(name).into());
    }
    Ok(Some(text))
}

/// Fast status checks installation only, never whether the timer is running.
pub(super) fn installed() -> bool {
    units()
        .and_then(|dir| PlatformRootedDir::open(&dir).ok())
        .is_some_and(|root| {
            FILES
                .iter()
                .all(|file| matches!(read(&root, file), Ok(Some(_))))
        })
}

/// Compare against the displaced file, so edits made while systemd was
/// answering are preserved. This also guards rollback of a failed install.
fn change(
    root: &PlatformRootedDir,
    name: &str,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<(), CliError> {
    if old == new {
        return Ok(());
    }
    let unchanged = |was: Existing<'_>| {
        match (was, old) {
            (Existing::Absent, None) => return Ok(()),
            (Existing::File(file), Some(expected)) => {
                let mut bytes = Vec::new();
                file.take(MAX.bytes + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| edited(name))?;
                if bytes == expected.as_bytes() {
                    return Ok(());
                }
            }
            _ => {}
        }
        Err(edited(name))
    };
    if let Some(text) = new {
        root.durable_write_replacing(
            name,
            text.as_bytes(),
            Some(0o600),
            PublishOptions::DURABLE,
            &unchanged,
        )?;
    } else {
        root.remove_entry_no_xdev_guarded(name, &unchanged)?;
    }
    Ok(())
}

// A login manager can use another XDG_CONFIG_HOME. Never start or
// stop a different timer with the same name.
fn check_path(dir: &Path, name: &str) -> Result<(), CliError> {
    let loaded = systemd(&["show", "--property=FragmentPath", "--value", name]).map_err(failed)?;
    if Path::new(loaded.trim_end()) != dir.join(name) {
        return Err(failed(format!("systemd did not load our {name}")));
    }
    Ok(())
}

fn active(dir: &Path) -> Result<bool, CliError> {
    let state = systemd(&["show", "--property=ActiveState", "--value", TIMER]).map_err(failed)?;
    match state.trim() {
        "active" => check_path(dir, TIMER).map(|()| true),
        "inactive" | "failed" => Ok(false),
        _ => Err(failed(format!("unexpected timer state {state:?}"))),
    }
}

fn stop(dir: &Path, has_timer: bool) -> Result<(), CliError> {
    if has_timer {
        systemd(&["disable", "--now", TIMER]).map_err(failed)?;
    } else if active(dir)? {
        systemd(&["stop", TIMER]).map_err(failed)?;
    }
    if active(dir)? {
        return Err(failed("the timer is still active"));
    }
    Ok(())
}

fn switch(dir: &Path, new: Option<[String; 2]>) -> Result<(), CliError> {
    user_systemd().map_err(failed)?;
    if new.is_some() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    // The final /. requires a directory, even if a FIFO replaced it.
    // waits: no, this command is Linux only.
    let lock = match fs::File::open(dir.join(".")) {
        Err(e) if new.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
            return stop(dir, false)
        }
        file => file?,
    };
    lock.try_lock()
        .map_err(|_| failed("another operation holds the unit folder"))?;
    let root = PlatformRootedDir::open(dir)?;
    root.assert_path_binding(dir)?;
    let (owner, mode) = root.owner_and_mode()?;
    if Some(owner) != checkpoint_fs::account::effective_uid() || mode & 0o022 != 0 {
        return Err(failed(
            "the user unit folder must be owned by you and writable only by you",
        ));
    }
    let was_on = active(dir)?;
    let Some(new) = new else {
        // Disable future scans even if somebody edited the service.
        // A foreign timer itself is never disabled or removed.
        let timer = read(&root, TIMER)?;
        stop(dir, timer.is_some())?;
        root.assert_path_binding(dir)?;
        change(&root, TIMER, timer.as_deref(), None)?;
        change(&root, SERVICE, read(&root, SERVICE)?.as_deref(), None)?;
        systemd(&["daemon-reload"]).map_err(failed)?;
        return Ok(());
    };
    let old = [read(&root, SERVICE)?, read(&root, TIMER)?];
    let mut written = 0;
    let mut starting = false;
    let mut start = || -> Result<(), CliError> {
        for (i, name) in FILES.into_iter().enumerate() {
            change(&root, name, old[i].as_deref(), Some(&new[i]))?;
            written += 1;
        }
        root.assert_path_binding(dir)?;
        systemd(&["daemon-reload"]).map_err(failed)?;
        for (name, text) in FILES.into_iter().zip(&new) {
            check_path(dir, name)?;
            if read(&root, name)?.as_ref() != Some(text) {
                return Err(edited(name).into());
            }
        }
        starting = true;
        systemd(&["enable", "--now", TIMER]).map_err(failed)?;
        if !active(dir)? {
            return Err(failed("the timer did not start"));
        }
        Ok(())
    };
    if let Err(err) = start() {
        if starting && !was_on {
            stop(dir, true)?;
        }
        for i in (0..written).rev() {
            change(&root, FILES[i], Some(&new[i]), old[i].as_deref())?;
        }
        let _ = systemd(&["daemon-reload"]);
        return Err(err);
    }
    Ok(())
}

pub(super) fn configure(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
    enable: bool,
) -> Result<i32, CliError> {
    let dir = units().ok_or_else(|| failed("no user configuration directory"))?;
    let sudo = enable && crate::ws_sudo_scan::sudo_scan_requested(parsed.flag_bool("sudo-scan"))?;
    switch(&dir, enable.then(|| texts(sudo)).transpose()?)?;
    let files = FILES.map(|name| Value::from(dir.join(name).to_string_lossy().as_ref()));
    let doc = JsonObject::from([
        ("schema", Value::Int(1)),
        ("action", if enable { "auto" } else { "off" }.into()),
        ("timer", enable.into()),
        ("sudo_scan", sudo.into()),
        ("files", Value::Array(files.into())),
    ]);
    let mut lines = if enable {
        vec![
            "Inventory timer enabled. Scans start a minute after activation and 30 minutes \
             after each run while user systemd is running."
                .into(),
            "No cleanup is applied. Use ckpt cleanup status or ckpt cleanup off.".into(),
        ]
    } else {
        vec!["Inventory timer disabled. A running scan can finish. Saved reports and archives remain.".into()]
    };
    if sudo {
        lines.push("Scans can use the installed holder helper through sudo -n.".into());
    }
    emit(parsed, &Value::Object(doc), &lines, stdout)?;
    Ok(0)
}
