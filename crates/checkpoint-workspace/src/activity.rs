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

/// The effective uid of this process, read from the owner of `/proc/self`
/// (the crate forbids `unsafe`, so no `geteuid`). `None` where there is no
/// `/proc`: ownership is then not judged.
#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|meta| meta.uid())
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

// "Is this path the tree or under it" and "the path column of a maps line"
// are shared with the privileged helper, so both scans judge holds alike.
use checkpoint_holder_scan::{map_path, under};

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

/// What `sudo -n` prints for each pid: `pid NUL kind NUL text NUL`, where
/// kind is `cwd`, `root`, `fd` (one record per descriptor) or `maps` (the
/// whole file), for EVERY thread under `/proc/<pid>/task` (a thread can
/// have a cwd, root or descriptor table of its own, and a leader that
/// exited first leaves `/proc/<pid>/cwd` gone while its threads run on; an
/// empty `maps`, a thread past `exit_mm`, is not printed), then `clear` once
/// the pid has been looked at. Only reads: `readlink` and `cat` on `/proc`.
/// A pid that exits before it is looked at prints nothing. The
/// `ckpt-holder-scan` helper replaces this where it is installed.
const SUDO_SCAN: &str = r#"for p in "$@"; do
d=/proc/$p
[ -d "$d" ] || continue
for t in "$d"/task/*; do
for k in cwd root; do l=$(readlink "$t/$k") && printf '%s\0%s\0%s\0' "$p" "$k" "$l"; done
for f in "$t"/fd/*; do l=$(readlink "$f") && printf '%s\0fd\0%s\0' "$p" "$l"; done
m=$(cat "$t/maps") && [ -n "$m" ] && printf '%s\0maps\0%s\0' "$p" "$m"
done
printf '%s\0clear\0\0' "$p"
done"#;

/// The path a helper verdict carries, or a placeholder when it did not
/// show one (the process runs setgid or holds capabilities).
#[cfg(target_os = "linux")]
fn shown_or_hidden(text: &[u8]) -> &[u8] {
    if text.is_empty() {
        b"(path not shown)"
    } else {
        text
    }
}

/// Where `ckpt-holder-scan` (crates/checkpoint-holder-scan) is installed
/// unless `CKPT_HOLDER_SCAN` names another path.
pub const HOLDER_SCAN_PATH: &str = "/usr/local/libexec/ckpt-holder-scan";

/// The installed holder-scan helper, if it is safe to hand to sudo: an
/// absolute path whose file name is `ckpt-holder-scan`, a regular file owned
/// by root that neither group nor others can write, every directory above it
/// owned by root and writable by neither group nor others. A helper the user
/// could replace would be a way to run anything as root, and any other
/// root-owned program (a shell, an interpreter) handed pids as arguments
/// would do something else entirely, so one that fails these checks is not
/// used (the shell scan is, and a sudoers rule that allows only the helper
/// refuses that: cannot tell).
#[cfg(target_os = "linux")]
fn trusted_helper() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("CKPT_HOLDER_SCAN")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(HOLDER_SCAN_PATH));
    trusted_helper_at(path)
}

#[cfg(target_os = "linux")]
fn trusted_helper_at(path: std::path::PathBuf) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    if !path.is_absolute() || path.file_name()? != "ckpt-holder-scan" {
        return None;
    }
    let root_only = |meta: &std::fs::Metadata| meta.uid() == 0 && meta.mode() & 0o022 == 0;
    // The path as given: the file itself is a regular file (not a link), and
    // every directory above it is root's and unwritable by others. A
    // symbolic link above it (`/usr/local -> var/usrlocal`) is accepted only
    // when root owns it; its own directory is checked as the next ancestor,
    // and where it leads is checked below.
    let file = std::fs::symlink_metadata(&path).ok()?;
    if !(file.file_type().is_file() && root_only(&file)) {
        return None;
    }
    for dir in path.ancestors().skip(1) {
        let meta = std::fs::symlink_metadata(dir).ok()?;
        let ok = if meta.file_type().is_symlink() {
            meta.uid() == 0
        } else {
            meta.is_dir() && root_only(&meta)
        };
        if !ok {
            return None;
        }
    }
    // Where it really is: the same rules on the resolved path, so a root-owned
    // link cannot lead into a directory someone else can write.
    let real = std::fs::canonicalize(&path).ok()?;
    let real_file = std::fs::symlink_metadata(&real).ok()?;
    if !(real_file.file_type().is_file() && root_only(&real_file)) {
        return None;
    }
    for dir in real.ancestors().skip(1) {
        let meta = std::fs::symlink_metadata(dir).ok()?;
        if !(meta.is_dir() && root_only(&meta)) {
            return None;
        }
    }
    Some(path)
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
    let mut command = std::process::Command::new("sudo");
    command.arg("-n");
    match trusted_helper() {
        // The fixed helper a sudoers rule can allow on its own.
        // It answers with verdicts for the given tree.
        Some(helper) => {
            command.arg("--").arg(helper).arg("--tree").arg(tree);
        }
        // No helper installed: the shell scan, which only a sudoers rule
        // allowing `/bin/sh` (in practice `ALL`) lets through.
        None => {
            command.arg("/bin/sh").arg("-c").arg(SUDO_SCAN).arg("sh");
        }
    }
    command
        .args(
            activity
                .unreadable_processes
                .iter()
                .map(|(pid, _)| pid.to_string()),
        )
        .stdin(std::process::Stdio::null());
    // A sudo that does not answer in time is stopped: the scan failed, so
    // the processes stay uninspected (cannot tell).
    let out = crate::git::output_within(&mut command, crate::git::subprocess_timeout_secs())
        .map_err(|err| err.reason("sudo"))?;
    if !out.status.success() && out.stdout.is_empty() {
        return Err(format!(
            "sudo -n refused (a password is needed, or sudo is not allowed): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    apply_scan_output(tree, &out.stdout, activity);
    Ok(())
}

/// Fold the privileged scan's records (the helper's verdicts or the shell
/// scan's raw links) into `activity`. A pid that printed nothing and still
/// runs stays uninspected: cannot tell, never clear.
#[cfg(target_os = "linux")]
fn apply_scan_output(tree: &Path, stdout: &[u8], activity: &mut Activity) {
    use std::os::unix::ffi::OsStrExt;
    let tree_bytes = tree.as_os_str().as_bytes();
    let mut fields = stdout.split(|b| *b == 0);
    let mut seen: Vec<u32> = Vec::new();
    let mut holds: Vec<(u32, &'static str, String)> = Vec::new();
    while let (Some(pid), Some(kind), Some(text)) = (fields.next(), fields.next(), fields.next()) {
        let Some(pid) = std::str::from_utf8(pid)
            .ok()
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        if !seen.contains(&pid) {
            seen.push(pid);
        }
        let hit: Option<(&'static str, &[u8])> = match kind {
            // The helper's verdicts. A path it does not show (a setgid or
            // capability process) is reported as such.
            b"clear" => None,
            b"hold-cwd" => Some(("cwd", shown_or_hidden(text))),
            b"hold-root" => Some(("root", shown_or_hidden(text))),
            b"hold-fd" => Some(("fd", shown_or_hidden(text))),
            b"hold-map" => Some(("map", shown_or_hidden(text))),
            // The shell scan's raw records, judged here.
            b"cwd" => under(tree_bytes, text).then_some(("cwd", text)),
            b"root" => under(tree_bytes, text).then_some(("root", text)),
            b"fd" => under(tree_bytes, text).then_some(("fd", text)),
            b"maps" => text
                .split(|b| *b == b'\n')
                .filter_map(map_path)
                .find(|path| under(tree_bytes, path))
                .map(|path| ("map", path)),
            _ => None,
        };
        if let Some((how, path)) = hit {
            if !holds.iter().any(|(p, _, _)| *p == pid) {
                holds.push((pid, how, String::from_utf8_lossy(path).into_owned()));
            }
        }
    }
    let mut still = Vec::new();
    for (pid, command) in std::mem::take(&mut activity.unreadable_processes) {
        if let Some((_, how, path)) = holds.iter().find(|(p, _, _)| *p == pid) {
            activity.holders.push(Holder {
                pid,
                command,
                how,
                path: path.clone(),
            });
        } else if !seen.contains(&pid) && Path::new(&format!("/proc/{pid}")).exists() {
            // Printed nothing yet still running: still unknown.
            still.push((pid, command));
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
                 unreadable entries); --sudo-scan reads the processes",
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
    fn scan_records_make_holders_clear_pids_or_leave_them_unknown() {
        // Pids that are certainly running: this test process and its parent.
        let me = std::process::id();
        let parent = std::os::unix::process::parent_id();
        let tree = Path::new("/w/agent");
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
        apply_scan_output(tree, out.as_bytes(), &mut activity);
        assert_eq!(activity.holders.len(), 1);
        assert_eq!(activity.holders[0].pid, me);
        assert_eq!(activity.holders[0].how, "fd");
        assert_eq!(activity.holders[0].path, "(path not shown)");
        assert_eq!(
            activity.unreadable_processes,
            vec![(parent, "b".to_string())]
        );

        // `clear` takes a pid off the unknown list; the shell scan's raw
        // records are judged here.
        let mut activity = Activity {
            unreadable_processes: vec![(me, "a".to_string()), (parent, "b".to_string())],
            ..Activity::default()
        };
        let out = format!("{me}\0clear\0\0{parent}\0cwd\0/w/agent/src\0");
        apply_scan_output(tree, out.as_bytes(), &mut activity);
        assert!(activity.unreadable_processes.is_empty());
        assert_eq!(activity.holders.len(), 1);
        assert_eq!(
            (
                activity.holders[0].pid,
                activity.holders[0].how,
                activity.holders[0].path.as_str()
            ),
            (parent, "cwd", "/w/agent/src")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_root_owned_ckpt_holder_scan_under_root_owned_directories_is_used() {
        // Root-owned and unwritable all the way up, but not the helper's name:
        // a shell or an interpreter given pids would do something else.
        assert_eq!(trusted_helper_at(PathBuf::from("/etc/passwd")), None);
        // The right name in a directory the user owns: replaceable, never used.
        let dir = scratch("helper");
        let own = dir.join("ckpt-holder-scan");
        std::fs::write(&own, b"#!/bin/sh\n").unwrap();
        assert_eq!(trusted_helper_at(own), None);
        // A relative path, a missing file and a symlink are never used.
        assert_eq!(trusted_helper_at(PathBuf::from("ckpt-holder-scan")), None);
        assert_eq!(trusted_helper_at(dir.join("missing")), None);
        let link_dir = dir.join("bin");
        std::fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", link_dir.join("ckpt-holder-scan")).unwrap();
        assert_eq!(trusted_helper_at(link_dir.join("ckpt-holder-scan")), None);
        // Installed for real (root-owned, under root-owned directories): used.
        let installed = PathBuf::from(HOLDER_SCAN_PATH);
        if std::fs::symlink_metadata(&installed).is_ok() {
            assert_eq!(trusted_helper_at(installed.clone()), Some(installed));
        }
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
