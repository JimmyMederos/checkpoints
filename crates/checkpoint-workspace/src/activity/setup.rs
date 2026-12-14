//! Whether `--sudo-scan` can work here, and what to tell a person whose
//! holder scan met processes it could not inspect (issue #104).
//!
//! [`check_holder_scan_setup`] runs `sudo -n` (never a password prompt) and
//! is only called by `ckpt ws setup-holder-scan`, which the person ran to
//! ask exactly that. [`uninspectable_advice`] never runs sudo: it only looks
//! at the helper file, so a refusal can say what to run without invoking
//! anything the person did not opt in to.

use std::path::PathBuf;

/// The outcome of one setup check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupState {
    Ok,
    /// The check ran and found what it looks for missing or wrong.
    Missing(String),
    /// The check could not be completed (sudo did not answer in time, a
    /// path could not be looked at).
    CannotTell(String),
    /// Not run, because an earlier check failed.
    Skipped,
}

impl SetupState {
    pub fn detail(&self) -> Option<&str> {
        match self {
            SetupState::Missing(why) | SetupState::CannotTell(why) => Some(why),
            SetupState::Ok | SetupState::Skipped => None,
        }
    }
}

/// One named check, in the order they run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupCheck {
    /// `helper_installed`, `helper_trusted`, `sudo_listed` or
    /// `sudo_passwordless`.
    pub name: &'static str,
    pub state: SetupState,
}

/// What `ckpt ws setup-holder-scan` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderScanSetup {
    /// The helper path as configured (`CKPT_HOLDER_SCAN` or the default).
    pub configured: PathBuf,
    /// Its fully resolved path, once it passed the trust check.
    pub resolved: Option<PathBuf>,
    pub checks: Vec<SetupCheck>,
}

impl HolderScanSetup {
    /// Every check passed: `--sudo-scan` will run the helper.
    pub fn ready(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| c.state == SetupState::Ok)
    }
}

/// Run the setup checks in order, each only once the one before passed:
/// the helper exists, it is safe to hand to sudo (root-owned, written by
/// root only, as is every directory on its path), `sudo -n -l` lists it, and
/// sudo runs it without a password (ignoring cached credentials).
#[cfg(target_os = "linux")]
pub fn check_holder_scan_setup() -> HolderScanSetup {
    let configured = super::helper::configured_helper();
    let mut setup = HolderScanSetup {
        configured: configured.clone(),
        resolved: None,
        checks: Vec::new(),
    };
    // `symlink_metadata`: a dangling link is something installed there, and
    // the trust check says what is wrong with it.
    let installed = match std::fs::symlink_metadata(&configured) {
        Ok(_) => SetupState::Ok,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => SetupState::Missing(format!(
            "no helper at {}: build and install it as printed above",
            configured.display()
        )),
        Err(err) => SetupState::CannotTell(format!(
            "{} could not be looked at: {err}",
            configured.display()
        )),
    };
    if !push(&mut setup, "helper_installed", installed) {
        return finish(setup);
    }
    let trusted = match super::helper::trusted_helper() {
        Ok(path) => {
            setup.resolved = Some(path);
            SetupState::Ok
        }
        Err(why) => SetupState::Missing(why),
    };
    if !push(&mut setup, "helper_trusted", trusted) {
        return finish(setup);
    }
    let path = setup.resolved.clone().unwrap_or_default();
    // Listing depends on sudoers' list policy; the second check runs the
    // helper (`--help`) the way a scan will, ignoring cached credentials.
    for (name, flags, what) in [
        ("sudo_listed", &["-n", "-l", "--"][..], "sudo -n -l"),
        (
            "sudo_passwordless",
            &["-n", "-k", "--"][..],
            "passwordless helper invocation",
        ),
    ] {
        let mut command = std::process::Command::new(super::SUDO_PATH);
        command
            .args(flags)
            .arg(&path)
            .arg("--help")
            .stdin(std::process::Stdio::null());
        let state =
            match crate::git::output_within(&mut command, crate::git::subprocess_timeout_secs()) {
                Ok(output) if output.status.success() => SetupState::Ok,
                Ok(output) => SetupState::Missing(format!(
                    "{what} failed ({}): {}. Add the sudoers entry printed above",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                )),
                Err(crate::git::Bounded::Spawn(err))
                    if err.kind() == std::io::ErrorKind::NotFound =>
                {
                    SetupState::Missing(format!("{} is not installed", super::SUDO_PATH))
                }
                Err(err) => SetupState::CannotTell(err.reason(what)),
            };
        if !push(&mut setup, name, state) {
            break;
        }
    }
    finish(setup)
}

#[cfg(not(target_os = "linux"))]
pub fn check_holder_scan_setup() -> HolderScanSetup {
    let mut setup = HolderScanSetup {
        configured: super::helper::configured_helper(),
        resolved: None,
        checks: Vec::new(),
    };
    push(
        &mut setup,
        "helper_installed",
        SetupState::Missing("process inspection is only available on Linux".to_string()),
    );
    finish(setup)
}

/// Record a check; `false` when it did not pass (the rest are skipped).
fn push(setup: &mut HolderScanSetup, name: &'static str, state: SetupState) -> bool {
    let passed = state == SetupState::Ok;
    setup.checks.push(SetupCheck { name, state });
    passed
}

/// The checks not reached, as skipped.
fn finish(mut setup: HolderScanSetup) -> HolderScanSetup {
    for name in SETUP_CHECKS.iter().skip(setup.checks.len()) {
        setup.checks.push(SetupCheck {
            name,
            state: SetupState::Skipped,
        });
    }
    setup
}

/// Every check, in order.
pub const SETUP_CHECKS: [&str; 4] = [
    "helper_installed",
    "helper_trusted",
    "sudo_listed",
    "sudo_passwordless",
];

/// The configured helper's fully resolved path when it is safe to hand to
/// sudo. Looks at files only: sudo is not run.
pub fn usable_helper() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    {
        let configured = super::helper::configured_helper();
        if std::fs::symlink_metadata(&configured)
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(format!(
                "no helper is installed at {}",
                configured.display()
            ));
        }
        super::helper::trusted_helper()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("process inspection is only available on Linux".to_string())
    }
}

/// How `--sudo-scan` went for the processes a holder scan could not
/// inspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SudoScan {
    /// Not asked for.
    Off,
    /// Asked for, and the helper could not be run (its own reason is
    /// reported beside this advice).
    Failed,
    /// The helper ran and did not answer for these processes.
    Ran,
}

/// What to run about processes of the user that the holder scan could not
/// inspect. Never runs sudo: whether the helper is usable is judged from
/// the helper file.
pub fn uninspectable_advice(scan: SudoScan) -> String {
    advice_for(scan, usable_helper())
}

fn advice_for(scan: SudoScan, helper: Result<PathBuf, String>) -> String {
    match (scan, helper) {
        (SudoScan::Ran, _) => "--sudo-scan ran, and the helper did not answer for them either \
                               (it answers only for a process all of whose user IDs are yours); \
                               `ckpt ws setup-holder-scan` checks the helper"
            .to_string(),
        (SudoScan::Failed, _) => "--sudo-scan could not run the helper, so they stay \
                                  uninspected: `ckpt ws setup-holder-scan` says what is missing"
            .to_string(),
        (SudoScan::Off, Ok(path)) => format!(
            "Pass --sudo-scan (or set CKPT_SUDO_SCAN=1) to inspect them through the helper at \
             {}; if sudo refuses, `ckpt ws setup-holder-scan` says what is missing",
            path.display()
        ),
        (SudoScan::Off, Err(why)) => format!(
            "The holder-scan helper is not set up ({why}): run `ckpt ws setup-holder-scan`, \
             do what it prints, then pass --sudo-scan (or set CKPT_SUDO_SCAN=1)"
        ),
    }
}

/// The processes a holder scan could not inspect, as `[{pid, command}]`
/// (the `uninspectable` detail of a refusal they caused).
pub fn uninspectable_json(processes: &[(u32, String)]) -> checkpoint_format::JsonValue {
    use checkpoint_format::{JsonObject, JsonValue};
    JsonValue::Array(
        processes
            .iter()
            .map(|(pid, command)| {
                JsonValue::Object(JsonObject::from([
                    ("pid", JsonValue::Int(i64::from(*pid))),
                    ("command", JsonValue::from(command.as_str())),
                ]))
            })
            .collect(),
    )
}

/// The processes a refusal's `uninspectable` detail names.
pub fn uninspectable_of(detail: &checkpoint_format::JsonObject) -> Vec<(u32, String)> {
    use checkpoint_format::JsonValue;
    detail
        .get(UNINSPECTABLE)
        .and_then(JsonValue::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|p| {
            let p = p.as_object()?;
            let pid = u32::try_from(p.get("pid")?.as_int()?).ok()?;
            Some((pid, p.get("command")?.as_str()?.to_string()))
        })
        .collect()
}

/// The refusal detail key that lists the processes a holder scan could
/// not inspect.
pub const UNINSPECTABLE: &str = "uninspectable";

/// `pid` and command of up to six uninspectable processes, then how many
/// more: `systemd 812, (sd-pam) 813 and 5 more`.
pub fn name_processes(processes: &[(u32, String)]) -> String {
    const SHOWN: usize = 6;
    let mut text = processes
        .iter()
        .take(SHOWN)
        .map(|(pid, command)| {
            if command.is_empty() {
                format!("pid {pid}")
            } else {
                format!("{command} {pid}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    if processes.len() > SHOWN {
        text.push_str(&format!(" and {} more", processes.len() - SHOWN));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_names_setup_only_when_the_helper_is_not_usable() {
        let missing = advice_for(
            SudoScan::Off,
            Err("no helper at /x/ckpt-holder-scan".to_string()),
        );
        assert!(missing.contains("ckpt ws setup-holder-scan`"), "{missing}");
        assert!(
            missing.contains("no helper at /x/ckpt-holder-scan"),
            "{missing}"
        );
        assert!(missing.contains("--sudo-scan"), "{missing}");
        assert!(missing.contains("CKPT_SUDO_SCAN=1"), "{missing}");
        let ready = advice_for(
            SudoScan::Off,
            Ok(PathBuf::from("/usr/local/libexec/ckpt-holder-scan")),
        );
        assert!(ready.starts_with("Pass --sudo-scan"), "{ready}");
        assert!(
            ready.contains("/usr/local/libexec/ckpt-holder-scan"),
            "{ready}"
        );
        assert!(
            !ready.contains("run `ckpt ws setup-holder-scan`"),
            "{ready}"
        );
        let tried = advice_for(SudoScan::Ran, Ok(PathBuf::from("/h")));
        assert!(tried.contains("--sudo-scan ran"), "{tried}");
        assert!(!tried.contains("Pass --sudo-scan"), "{tried}");
        // A helper that never ran is not said to have run.
        let failed = advice_for(SudoScan::Failed, Ok(PathBuf::from("/h")));
        assert!(!failed.contains(" ran"), "{failed}");
        assert!(failed.contains("ckpt ws setup-holder-scan"), "{failed}");
    }

    #[test]
    fn processes_are_named_briefly() {
        let few = vec![(812, "systemd".to_string()), (813, String::new())];
        assert_eq!(name_processes(&few), "systemd 812, pid 813");
        let many: Vec<(u32, String)> = (1..=9).map(|p| (p, format!("p{p}"))).collect();
        assert_eq!(
            name_processes(&many),
            "p1 1, p2 2, p3 3, p4 4, p5 5, p6 6 and 3 more"
        );
    }

    #[test]
    fn readiness_is_every_check_ok() {
        let base = |states: [SetupState; 4]| HolderScanSetup {
            configured: PathBuf::from("/h"),
            resolved: None,
            checks: SETUP_CHECKS
                .iter()
                .zip(states)
                .map(|(name, state)| SetupCheck { name, state })
                .collect(),
        };
        let ok = base([
            SetupState::Ok,
            SetupState::Ok,
            SetupState::Ok,
            SetupState::Ok,
        ]);
        assert!(ok.ready());
        let empty = HolderScanSetup {
            configured: PathBuf::from("/h"),
            resolved: None,
            checks: Vec::new(),
        };
        assert!(!empty.ready());
        let slow = base([
            SetupState::Ok,
            SetupState::Ok,
            SetupState::CannotTell("timeout".into()),
            SetupState::Skipped,
        ]);
        assert!(!slow.ready());
        let absent = base([
            SetupState::Missing("none".into()),
            SetupState::Skipped,
            SetupState::Skipped,
            SetupState::Skipped,
        ]);
        assert!(!absent.ready());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_missing_helper_is_reported_missing_and_sudo_is_never_reached() {
        let finished = finish({
            let mut setup = HolderScanSetup {
                configured: PathBuf::from("/nonexistent/ckpt-holder-scan"),
                resolved: None,
                checks: Vec::new(),
            };
            push(
                &mut setup,
                "helper_installed",
                SetupState::Missing("no helper".into()),
            );
            setup
        });
        let names: Vec<_> = finished.checks.iter().map(|c| c.name).collect();
        assert_eq!(names, SETUP_CHECKS);
        assert!(finished.checks[1..]
            .iter()
            .all(|c| c.state == SetupState::Skipped));
    }
}
