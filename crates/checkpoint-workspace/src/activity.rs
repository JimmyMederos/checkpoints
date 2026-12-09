//! Evidence that a workspace tree is in use, for `ws reclaim --stale`
//! (docs/HAZARDS.md, "Agent-box reclaim", Activity evidence). Read-only: the
//! tree is walked with `lstat` (links are never followed, other mounts are
//! not entered) and `/proc` is read; nothing is opened for writing.
//!
//! No single signal proves a tree is abandoned, so this module only gathers
//! them; the caller decides. What it reports:
//!
//! - the newest change time (`ctime`) of any entry, which a program cannot
//!   set back (H111), leaving out what `ws adopt` itself wrote
//!   ([`OWN_WRITES`]);
//! - entries owned by another account (a test run under `sudo` leaves root's
//!   files: H107);
//! - processes of this user whose current directory, root, an open file or
//!   a memory mapping is under the tree, and processes of this user whose
//!   `/proc` entries could not be read (H106, H107). Other accounts'
//!   processes cannot be inspected without privilege and are only counted.

// The walk and the process scan are Unix and Linux only; elsewhere their
// helpers stand unused (and `observe` reports what it could not do).
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How many paths of each kind are kept for the report; counts stay exact.
const SAMPLES: usize = 5;

/// Entries `ws adopt` itself changes when it writes the marker: the marker,
/// the root directory that gains it, and a standalone clone's
/// `.git/info/exclude` (and its directory) that names it. Their change time
/// is not the tree's activity when it is no later than the marker's own
/// change time plus [`OWN_WRITE_SLACK`]; any later change still counts.
const OWN_WRITES: [&str; 4] = [
    crate::registry::MARKER_FILE,
    ".",
    ".git/info",
    ".git/info/exclude",
];
const OWN_WRITE_SLACK: Duration = Duration::from_secs(2);

/// A process that holds the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    /// The process name (`/proc/<pid>/comm`), or empty.
    pub command: String,
    /// `cwd`, `root`, `fd` or `map`.
    pub how: &'static str,
    /// The path under the tree, as the kernel reports it.
    pub path: String,
}

/// What [`observe`] found.
#[derive(Debug, Clone, Default)]
pub struct Activity {
    /// Entries looked at, the root included.
    pub entries: u64,
    /// The newest `ctime` of any entry, with the entry's path relative to
    /// the tree (`.` for the root).
    pub newest_change: Option<(SystemTime, String)>,
    /// Entries owned by another account: count, and a sample of
    /// `(relative path, uid)`.
    pub foreign_owned: u64,
    pub foreign_sample: Vec<(String, u32)>,
    /// Entries that could not be looked at: count and a sample.
    pub unreadable: u64,
    pub unreadable_sample: Vec<String>,
    /// Directories on another mount, not entered (the reclaim plan refuses
    /// on them separately: H1).
    pub other_mounts: u64,
    /// Processes of this user holding the tree (one row per process).
    pub holders: Vec<Holder>,
    /// Processes of this user whose `/proc` entries could not be read, with
    /// their names: a process that marks itself not dumpable (`sshd`,
    /// `ssh-agent`, `systemd --user`, and some agents, Codex among them)
    /// cannot be inspected without privilege. [`rescan_with_sudo`] reads
    /// them through `sudo -n`.
    pub unreadable_processes: Vec<(u32, String)>,
    /// Processes of other accounts, which were not inspected.
    pub other_account_processes: u64,
    /// `false` where `/proc` is not available: the holder scan did not run
    /// and nothing can be said about holders.
    pub process_scan: bool,
}

impl Activity {
    /// How long ago the newest change was, measured at `now`. `None` when
    /// nothing was seen, or the newest change is in the future.
    pub fn idle_for(&self, now: SystemTime) -> Option<Duration> {
        let (newest, _) = self.newest_change.as_ref()?;
        now.duration_since(*newest).ok()
    }
}

/// Only the process half of [`observe`]: which of the user's processes hold
/// `tree` (and which could not be looked at), without walking the tree.
pub fn observe_holders(tree: &Path) -> Activity {
    let mut activity = Activity::default();
    scan_processes(tree, &mut activity);
    activity
}

/// Gather the activity evidence for `tree` (an absolute, canonical path).
pub fn observe(tree: &Path) -> Activity {
    let mut activity = Activity::default();
    walk(tree, &mut activity);
    scan_processes(tree, &mut activity);
    activity
}

#[cfg(unix)]
fn walk(tree: &Path, activity: &mut Activity) {
    use std::os::unix::fs::MetadataExt;
    let me = current_uid();
    let root_dev = match std::fs::symlink_metadata(tree) {
        Ok(meta) => meta.dev(),
        Err(_) => {
            note_unreadable(activity, ".");
            return;
        }
    };
    let mut own_writes: Vec<(SystemTime, String)> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let full = tree.join(&rel);
        let shown = if rel.as_os_str().is_empty() {
            ".".to_string()
        } else {
            rel.to_string_lossy().into_owned()
        };
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                note_unreadable(activity, &shown);
                continue;
            }
        };
        activity.entries += 1;
        let ctime = UNIX_EPOCH
            + Duration::new(
                u64::try_from(meta.ctime()).unwrap_or(0),
                u32::try_from(meta.ctime_nsec()).unwrap_or(0),
            );
        if OWN_WRITES.contains(&shown.as_str()) {
            own_writes.push((ctime, shown.clone()));
        } else {
            note_change(activity, ctime, &shown);
        }
        if me.is_some_and(|me| meta.uid() != me) {
            activity.foreign_owned += 1;
            if activity.foreign_sample.len() < SAMPLES {
                activity.foreign_sample.push((shown.clone(), meta.uid()));
            }
        }
        if !meta.is_dir() {
            continue;
        }
        if meta.dev() != root_dev {
            activity.other_mounts += 1;
            continue;
        }
        match std::fs::read_dir(&full) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => stack.push(rel.join(entry.file_name())),
                        Err(_) => note_unreadable(activity, &shown),
                    }
                }
            }
            Err(_) => note_unreadable(activity, &shown),
        }
    }
    let marker_time = own_writes
        .iter()
        .find(|(_, path)| path == crate::registry::MARKER_FILE)
        .map(|(at, _)| *at);
    for (ctime, path) in own_writes {
        let explained = path == crate::registry::MARKER_FILE
            || marker_time.is_some_and(|marker| ctime <= marker + OWN_WRITE_SLACK);
        if !explained {
            note_change(activity, ctime, &path);
        }
    }
}

fn note_change(activity: &mut Activity, ctime: SystemTime, path: &str) {
    if activity
        .newest_change
        .as_ref()
        .is_none_or(|(newest, _)| ctime > *newest)
    {
        activity.newest_change = Some((ctime, path.to_string()));
    }
}

#[cfg(not(unix))]
fn walk(_tree: &Path, activity: &mut Activity) {
    note_unreadable(activity, ".");
}

fn note_unreadable(activity: &mut Activity, path: &str) {
    activity.unreadable += 1;
    if activity.unreadable_sample.len() < SAMPLES {
        activity.unreadable_sample.push(path.to_string());
    }
}

/// The effective uid of this process (`geteuid(2)` on Unix); `None` elsewhere.
#[cfg(unix)]
fn current_uid() -> Option<u32> {
    checkpoint_fs::account::effective_uid()
}

#[cfg(target_os = "linux")]
fn scan_processes(tree: &Path, activity: &mut Activity) {
    use checkpoint_holder_scan::Judgement;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let Some(me) = current_uid() else {
        return;
    };
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return;
    };
    activity.process_scan = true;
    let tree_bytes = tree.as_os_str().as_bytes();
    let own_pid = std::process::id();
    let mut candidates = Vec::new();
    for entry in procs.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        let dir = entry.path();
        let owner = match std::fs::metadata(&dir) {
            Ok(meta) => meta.uid(),
            // Exited since the listing.
            Err(_) => continue,
        };
        if owner != me {
            activity.other_account_processes += 1;
            continue;
        }
        candidates.push((pid, dir));
    }
    let proc_dirs: Vec<PathBuf> = candidates.iter().map(|(_, dir)| dir.clone()).collect();
    let answers = checkpoint_holder_scan::judge_processes(&proc_dirs, tree_bytes);
    for ((pid, dir), answer) in candidates.into_iter().zip(answers) {
        match answer {
            Judgement::Gone => {}
            Judgement::Unreadable => activity.unreadable_processes.push((pid, command_of(&dir))),
            Judgement::Clear => {}
            Judgement::Holds { how, path } => activity.holders.push(Holder {
                pid,
                command: command_of(&dir),
                how,
                path: String::from_utf8_lossy(&path).into_owned(),
            }),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn scan_processes(_tree: &Path, _activity: &mut Activity) {}

/// `/proc/<pid>/comm`, which stays readable for a process that is not.
fn command_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("comm"))
        .map(|c| c.trim().to_string())
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
const SUDO_PATH: &str = "/usr/bin/sudo";

/// Where `ckpt-holder-scan` (crates/checkpoint-holder-scan) is installed
/// unless `CKPT_HOLDER_SCAN` names another path.
pub const HOLDER_SCAN_PATH: &str = "/usr/local/libexec/ckpt-holder-scan";

/// The configured holder-scan helper, if it is safe to hand to sudo: an
/// absolute path whose file name is `ckpt-holder-scan`, a regular file owned
/// by root that neither group nor others can write, every directory above it
/// owned by root and writable by neither group nor others. A helper the user
/// could replace would be a way to run anything as root, and any other
/// root-owned program (a shell, an interpreter) handed pids as arguments
/// would do something else entirely, so one that fails these checks is not
/// used and the scan stays cannot tell.
#[cfg(target_os = "linux")]
fn trusted_helper() -> Result<PathBuf, String> {
    let path = std::env::var_os("CKPT_HOLDER_SCAN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(HOLDER_SCAN_PATH));
    trusted_helper_at(path)
}

#[cfg(target_os = "linux")]
fn root_owned_and_protected(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == 0 && meta.mode() & 0o022 == 0
}

#[cfg(target_os = "linux")]
fn holder_scan_metadata(path: &Path) -> Result<std::fs::Metadata, String> {
    std::fs::symlink_metadata(path)
        .map_err(|err| format!("cannot inspect holder-scan path {}: {err}", path.display()))
}

#[cfg(target_os = "linux")]
fn check_helper_parents(path: &Path, allow_symlinks: bool) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    for dir in path.ancestors().skip(1) {
        let meta = holder_scan_metadata(dir)?;
        if allow_symlinks && meta.file_type().is_symlink() && meta.uid() == 0 {
            continue;
        }
        if !(meta.is_dir() && root_owned_and_protected(&meta)) {
            return Err(format!(
                "holder-scan parent {} must be a root-owned directory with no group or other write access",
                dir.display()
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_helper_file(path: &Path) -> Result<(), String> {
    let meta = holder_scan_metadata(path)?;
    if meta.is_file() && root_owned_and_protected(&meta) {
        Ok(())
    } else {
        Err(format!(
            "holder-scan helper {} must be a root-owned regular file with no group or other write access",
            path.display()
        ))
    }
}

#[cfg(target_os = "linux")]
fn trusted_helper_at(path: PathBuf) -> Result<PathBuf, String> {
    if !path.is_absolute() || path.file_name() != Some(std::ffi::OsStr::new("ckpt-holder-scan")) {
        return Err(format!(
            "holder-scan helper {} must be an absolute path named ckpt-holder-scan",
            path.display()
        ));
    }
    check_helper_file(&path)?;
    // A root-owned ancestor symlink is acceptable when the destination
    // and every parent of the resolved path also pass the checks.
    check_helper_parents(&path, true)?;
    let real = std::fs::canonicalize(&path).map_err(|err| {
        format!(
            "cannot resolve holder-scan helper {}: {err}",
            path.display()
        )
    })?;
    check_helper_file(&real)?;
    check_helper_parents(&real, false)?;
    Ok(path)
}

/// Check the configured helper and its sudo authorization without prompting.
#[cfg(target_os = "linux")]
pub fn check_holder_scan_setup() -> Result<(), String> {
    let path = trusted_helper()?;
    // Listing depends on sudoers' list policy. Also verify the helper runs
    // without a password, ignoring any cached sudo credentials.
    for (flags, check) in [
        (&["-n", "-l", "--"][..], "sudo -n -l"),
        (&["-n", "-k", "--"][..], "passwordless helper invocation"),
    ] {
        let mut command = std::process::Command::new(SUDO_PATH);
        command
            .args(flags)
            .arg(&path)
            .arg("--help")
            .stdin(std::process::Stdio::null());
        let output = crate::git::output_within(&mut command, crate::git::subprocess_timeout_secs())
            .map_err(|err| err.reason(check))?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "{check} failed ({}): {}",
                output.status,
                why.trim()
            ));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn check_holder_scan_setup() -> Result<(), String> {
    Err("process inspection is only available on Linux".to_string())
}

/// Inspect the processes [`observe`] could not, through `sudo -n` (never a
/// password prompt). Each one inspected leaves `unreadable_processes`, and
/// becomes a holder if it holds the tree. `Err` when sudo is not available
/// without a password, fails or does not answer in time: nothing is changed
/// then.
#[cfg(target_os = "linux")]
pub fn rescan_with_sudo(tree: &Path, activity: &mut Activity) -> Result<(), String> {
    if activity.unreadable_processes.is_empty() {
        return Ok(());
    }
    let setup = |why| format!("{why}. See `ckpt ws setup-holder-scan`.");
    let helper = trusted_helper().map_err(setup)?;
    let mut command = std::process::Command::new(SUDO_PATH);
    command
        .args(["-n", "--"])
        .arg(helper)
        .arg("--tree")
        .arg(tree);
    command
        .args(
            activity
                .unreadable_processes
                .iter()
                .map(|(pid, _)| pid.to_string()),
        )
        .stdin(std::process::Stdio::null());
    apply_successful_scan(
        &mut command,
        crate::git::subprocess_timeout_secs(),
        activity,
    )
    .map_err(setup)
}

#[cfg(target_os = "linux")]
fn apply_successful_scan(
    command: &mut std::process::Command,
    timeout_secs: u64,
    activity: &mut Activity,
) -> Result<(), String> {
    let out = crate::git::output_within(command, timeout_secs).map_err(|err| err.reason("sudo"))?;
    if !out.status.success() {
        return Err(format!(
            "sudo -n holder scan failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    apply_scan_output(&out.stdout, activity);
    Ok(())
}

/// Only a complete verdict from the helper can answer for a live pid.
/// Older helpers included a path in the third field. Discard it.
#[cfg(target_os = "linux")]
fn apply_scan_output(stdout: &[u8], activity: &mut Activity) {
    let mut fields = stdout.split(|b| *b == 0).peekable();
    let mut verdicts = std::collections::HashMap::new();
    while let (Some(pid), Some(kind), Some(_)) = (fields.next(), fields.next(), fields.next()) {
        if fields.peek().is_none() {
            break; // The final field did not end in a NUL.
        }
        let Some(pid) = std::str::from_utf8(pid)
            .ok()
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        let how = match kind {
            b"clear" => None,
            b"hold-cwd" => Some("cwd"),
            b"hold-root" => Some("root"),
            b"hold-fd" => Some("fd"),
            b"hold-map" => Some("map"),
            _ => continue,
        };
        // A duplicate clear must never erase evidence that the pid holds
        // the tree. Keep the first hold regardless of record order.
        verdicts
            .entry(pid)
            .and_modify(|previous: &mut Option<_>| *previous = previous.or(how))
            .or_insert(how);
    }
    let mut still = Vec::new();
    for (pid, command) in std::mem::take(&mut activity.unreadable_processes) {
        match verdicts.get(&pid) {
            Some(Some(how)) => activity.holders.push(Holder {
                pid,
                command,
                how,
                path: "(path not shown)".to_string(),
            }),
            Some(None) => {}
            None => {
                let proc_dir = format!("/proc/{pid}");
                let gone = std::fs::metadata(proc_dir)
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound);
                if !gone {
                    still.push((pid, command));
                }
            }
        }
    }
    activity.unreadable_processes = still;
}

#[cfg(not(target_os = "linux"))]
pub fn rescan_with_sudo(_tree: &Path, _activity: &mut Activity) -> Result<(), String> {
    Err("process inspection is only available on Linux".to_string())
}

/// Anything that says the tree at `path` is in use: a process of the user
/// holding it, an entry another account owns, or a process of the user that
/// could not be inspected. `None` when nothing does. The tree's change time
/// is not looked at (a move into the trash changes it). What a stale
/// reclaim's quarantine and purge ask before they act.
pub(crate) fn stale_blocker(path: &Path, sudo_scan: bool) -> Option<(String, &'static str)> {
    let mut seen = observe(path);
    if sudo_scan {
        if let Err(why) = rescan_with_sudo(path, &mut seen) {
            return Some((format!("--sudo-scan failed: {why}"), "ws/cannot-tell"));
        }
    }
    if let Some(holder) = seen.holders.first() {
        return Some((
            format!(
                "{} (pid {}) is using it ({} {})",
                if holder.command.is_empty() {
                    "a process"
                } else {
                    &holder.command
                },
                holder.pid,
                holder.how,
                holder.path
            ),
            "ws/stale-in-use",
        ));
    }
    if seen.foreign_owned > 0 {
        return Some((
            format!(
                "{} entries in it are owned by another account",
                seen.foreign_owned
            ),
            "ws/stale-in-use",
        ));
    }
    if !seen.process_scan || !seen.unreadable_processes.is_empty() || seen.unreadable > 0 {
        let names: Vec<String> = seen
            .unreadable_processes
            .iter()
            .take(6)
            .map(|(pid, command)| format!("{command} {pid}"))
            .collect();
        return Some((
            format!(
                "whether anything is using it cannot be told ({} uninspectable processes: {}; {} \
                 unreadable entries). Run `ckpt ws setup-holder-scan` for setup instructions, then pass --sudo-scan",
                seen.unreadable_processes.len(),
                names.join(", "),
                seen.unreadable
            ),
            "ws/cannot-tell",
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn an_incomplete_pid_record_leaves_it_unknown() {
        let pid = std::process::id();
        let pending = vec![(pid, "agent".to_string())];
        let mut activity = Activity {
            unreadable_processes: pending.clone(),
            ..Activity::default()
        };
        let partial = format!("{pid}\0clear\0");
        apply_scan_output(partial.as_bytes(), &mut activity);
        assert_eq!(activity.unreadable_processes, pending);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hold_wins_over_a_duplicate_clear_in_either_order() {
        let pid = std::process::id();
        for (first, second) in [("hold-fd", "clear"), ("clear", "hold-fd")] {
            let mut activity = Activity {
                unreadable_processes: vec![(pid, "agent".to_string())],
                ..Activity::default()
            };
            let output = format!("{pid}\0{first}\0\0{pid}\0{second}\0\0");
            apply_scan_output(output.as_bytes(), &mut activity);
            assert_eq!(activity.holders.len(), 1, "{first} then {second}");
            assert_eq!(activity.holders[0].pid, pid);
            assert_eq!(activity.holders[0].how, "fd");
            assert!(activity.unreadable_processes.is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_records_make_holders_clear_pids_or_leave_them_unknown() {
        // Pids that are certainly running: this test process and its parent.
        let me = std::process::id();
        let parent = std::os::unix::process::parent_id();
        let mut activity = Activity {
            unreadable_processes: vec![
                (me, "a".to_string()),
                (parent, "b".to_string()),
                (u32::MAX - 1, "gone".to_string()),
            ],
            ..Activity::default()
        };
        // The helper: `me` holds the tree (path not shown), `parent` printed
        // nothing; the gone pid printed nothing and no longer runs.
        let out = format!("{me}\0hold-fd\0\0");
        apply_scan_output(out.as_bytes(), &mut activity);
        assert_eq!(activity.holders.len(), 1);
        assert_eq!(activity.holders[0].pid, me);
        assert_eq!(activity.holders[0].how, "fd");
        assert_eq!(activity.holders[0].path, "(path not shown)");
        assert_eq!(
            activity.unreadable_processes,
            vec![(parent, "b".to_string())]
        );

        // A complete `clear` takes a pid off the unknown list. A path
        // supplied by an older helper is discarded.
        let mut activity = Activity {
            unreadable_processes: vec![(me, "a".to_string()), (parent, "b".to_string())],
            ..Activity::default()
        };
        let out = format!("{me}\0clear\0\0{parent}\0hold-cwd\0/w/agent/src\0");
        apply_scan_output(out.as_bytes(), &mut activity);
        assert!(activity.unreadable_processes.is_empty());
        assert_eq!(activity.holders.len(), 1);
        assert_eq!(
            (
                activity.holders[0].pid,
                activity.holders[0].how,
                activity.holders[0].path.as_str()
            ),
            (parent, "cwd", "(path not shown)")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_or_timed_out_scan_leaves_every_pid_unknown() {
        let pid = std::process::id();
        let pending = vec![(pid, "agent".to_string())];
        for ending in ["exit 2", "exec sleep 30"] {
            let mut activity = Activity {
                unreadable_processes: pending.clone(),
                ..Activity::default()
            };
            let script = format!("printf '%s\\0clear\\0\\0' {pid}; {ending}");
            let mut command = std::process::Command::new("/bin/sh");
            command.args(["-c", &script]);
            assert!(apply_successful_scan(&mut command, 1, &mut activity).is_err());
            assert_eq!(activity.unreadable_processes, pending);
            assert!(activity.holders.is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_root_owned_ckpt_holder_scan_under_root_owned_directories_is_used() {
        // Root-owned and unwritable all the way up, but not the helper's name:
        // a shell or an interpreter given pids would do something else.
        assert!(trusted_helper_at(PathBuf::from("/etc/passwd")).is_err());
        // The right name in a directory the user owns: replaceable, never used.
        let dir = scratch("helper");
        let own = dir.join("ckpt-holder-scan");
        std::fs::write(&own, b"#!/bin/sh\n").unwrap();
        assert!(trusted_helper_at(own).is_err());
        // A relative path, a missing file and a symlink are never used.
        assert!(trusted_helper_at(PathBuf::from("ckpt-holder-scan")).is_err());
        assert!(trusted_helper_at(dir.join("missing")).is_err());
        let link_dir = dir.join("bin");
        std::fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", link_dir.join("ckpt-holder-scan")).unwrap();
        assert!(trusted_helper_at(link_dir.join("ckpt-holder-scan")).is_err());
        // Installed for real (root-owned, under root-owned directories): used.
        let installed = PathBuf::from(HOLDER_SCAN_PATH);
        if std::fs::symlink_metadata(&installed).is_ok() {
            assert_eq!(trusted_helper_at(installed.clone()), Ok(installed));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_parent_refusal_names_the_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("helper-parent");
        let parent = dir.join("writable");
        std::fs::create_dir(&parent).unwrap();
        let helper = parent.join("ckpt-holder-scan");
        for mode in [0o2775, 0o777] {
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
            let why = check_helper_parents(&helper, true).unwrap_err();
            assert!(why.contains(&parent.display().to_string()), "{why}");
            assert!(why.contains("no group or other write access"), "{why}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn scratch(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-activity-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tree/src")).unwrap();
        std::fs::write(dir.join("tree/src/lib.rs"), "fn a() {}\n").unwrap();
        dir.canonicalize().unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_quiet_tree_has_no_holders_and_its_newest_change_is_named() {
        let dir = scratch("quiet");
        let tree = dir.join("tree");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(tree.join("src/new.rs"), "fn b() {}\n").unwrap();
        let seen = observe(&tree);
        assert!(seen.process_scan);
        assert!(seen.holders.is_empty(), "{:?}", seen.holders);
        assert_eq!(seen.entries, 4);
        assert_eq!(seen.unreadable, 0);
        assert_eq!(seen.foreign_owned, 0);
        let (_, newest) = seen.newest_change.clone().unwrap();
        // Creating the file changed it and its directory at the same time.
        assert!(newest == "src/new.rs" || newest == "src", "{newest}");
        assert!(seen.idle_for(SystemTime::now()).unwrap() < Duration::from_secs(60));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_working_in_the_tree_or_holding_a_file_is_a_holder() {
        let dir = scratch("held");
        let tree = dir.join("tree");
        // cwd under the tree
        let mut cwd = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(tree.join("src"))
            .spawn()
            .unwrap();
        // an open file under the tree, cwd elsewhere
        let mut fd = std::process::Command::new("sh")
            .arg("-c")
            .arg("exec 3<\"$0\"; exec sleep 30")
            .arg(tree.join("src/lib.rs"))
            .current_dir(&dir)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let seen = observe(&tree);
        let _ = cwd.kill();
        let _ = fd.kill();
        let _ = cwd.wait();
        let _ = fd.wait();
        let by_pid = |pid: u32| seen.holders.iter().find(|h| h.pid == pid).cloned();
        let c = by_pid(cwd.id()).expect("cwd holder");
        assert_eq!(c.how, "cwd");
        assert!(c.path.ends_with("/tree/src"), "{}", c.path);
        let f = by_pid(fd.id()).expect("fd holder");
        assert_eq!(f.how, "fd");
        assert!(f.path.ends_with("/tree/src/lib.rs"), "{}", f.path);
        // A sibling directory is not the tree.
        let sibling = observe(&dir.join("tree-other"));
        assert!(sibling.holders.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// H75's shape: a program maps a file and closes the descriptor; only the
    /// mapping still holds it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_mapping_with_its_descriptor_closed_is_a_holder() {
        if std::process::Command::new("python3")
            .arg("-c")
            .arg("pass")
            .status()
            .map_or(true, |s| !s.success())
        {
            eprintln!("SKIPPED: python3 is not available to map a file");
            return;
        }
        let dir = scratch("mapped");
        let tree = dir.join("tree");
        let file = tree.join("src/db.bin");
        std::fs::write(&file, vec![b'x'; 8192]).unwrap();
        let ready = dir.join("mapped.ready");
        let mut child = std::process::Command::new("python3")
            .arg("-I")
            .arg("-c")
            // libc's mmap, not Python's (which keeps a duplicate descriptor):
            // MAP_SHARED, read and write, then the only descriptor is closed.
            .arg(concat!(
                "import ctypes,os,sys,time\n",
                "libc=ctypes.CDLL(None)\n",
                "libc.mmap.restype=ctypes.c_void_p\n",
                "libc.mmap.argtypes=[ctypes.c_void_p,ctypes.c_size_t,ctypes.c_int,ctypes.c_int,ctypes.c_int,ctypes.c_long]\n",
                "fd=os.open(sys.argv[1],os.O_RDWR)\n",
                "assert libc.mmap(None,8192,3,1,fd,0) not in (None,ctypes.c_void_p(-1).value)\n",
                "os.close(fd)\n",
                "open(sys.argv[2],'w').close()\n",
                "time.sleep(30)\n",
            ))
            .arg(&file)
            .arg(&ready)
            .current_dir(&dir)
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        while !ready.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the mapping never became ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let seen = observe(&tree);
        let _ = child.kill();
        let _ = child.wait();
        let held = seen
            .holders
            .iter()
            .find(|h| h.pid == child.id())
            .expect("mapping holder");
        assert_eq!(held.how, "map");
        assert!(held.path.ends_with("/tree/src/db.bin"), "{}", held.path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ws adopt` writes the marker into the root: that is not the tree's
    /// activity. A change after it is.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_marker_write_is_not_activity_but_a_later_change_is() {
        let dir = scratch("own-write");
        let tree = dir.join("tree");
        let before = observe(&tree).newest_change.unwrap();
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(tree.join(crate::registry::MARKER_FILE), "{}").unwrap();
        let after = observe(&tree).newest_change.unwrap();
        assert_eq!(
            after, before,
            "the marker and the root it changed are left out"
        );

        std::thread::sleep(OWN_WRITE_SLACK + Duration::from_millis(200));
        std::fs::remove_file(tree.join("src/lib.rs")).unwrap();
        let (_, path) = observe(&tree).newest_change.unwrap();
        assert_eq!(path, "src", "a later delete changes its directory");

        std::thread::sleep(OWN_WRITE_SLACK + Duration::from_millis(200));
        std::fs::write(tree.join("top.txt"), "x").unwrap();
        let (_, path) = observe(&tree).newest_change.unwrap();
        assert_eq!(path, "top.txt");
        std::fs::remove_file(tree.join("top.txt")).unwrap();
        let (_, path) = observe(&tree).newest_change.unwrap();
        assert_eq!(path, ".", "a later change to the root itself counts");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
