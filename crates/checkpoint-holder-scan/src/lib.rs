//! The privileged half of `ckpt ws reclaim --stale --sudo-scan`.
//!
//! Some of a user's own processes cannot be inspected without privilege:
//! they mark themselves not dumpable (Codex while it works), run setgid
//! (`ssh-agent` on Ubuntu runs as group `_ssh`) or hold capabilities
//! (`systemd --user` keeps `CAP_WAKE_ALARM`). The stale reclaim then cannot
//! tell whether they use a tree. This executable answers that one question
//! for the pids it is given: does the process hold the tree, and how?
//!
//! It exists so the scan can be allowed in sudoers on its own:
//!
//! ```text
//! <user> ALL=(root) NOPASSWD: /usr/local/libexec/ckpt-holder-scan
//! ```
//!
//! The helper checks that PATH is a directory owned by SUDO_UID. It scans
//! only pids whose /proc directory and all four UID fields belong to that
//! user. SUDO_UID 0 is refused, as is a mismatch with a set audit login UID.
//! It checks the process identity again after the scan. An unreadable or
//! changed process gets no verdict.
//!
//! Output is `pid NUL kind NUL NUL`, where kind is `clear`, `hold-cwd`,
//! `hold-root`, `hold-fd` or `hold-map`. Every live thread is asked (see
//! [`judge_process`]). A `maps` read over [`MAX_MAPS_BYTES`] leaves the
//! process unanswered. The helper writes only to stdout or stderr and
//! starts no subprocesses.
//!
//! [`under`] and [`map_path`] are shared with `ckpt`'s own unprivileged scan,
//! so both judge "holds the tree" by the same rule.

#![forbid(unsafe_code)]

use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod batch;
#[cfg(target_os = "linux")]
pub use batch::judge_processes;

/// The most pids one run accepts; a scan names the user's uninspectable
/// processes, a handful in practice.
pub const MAX_PIDS: usize = 4096;

/// The most bytes read from one `maps` file. A longer one leaves its pid
/// unanswered (cannot tell), never `clear`.
pub const MAX_MAPS_BYTES: u64 = 64 << 20;

/// The audit login uid of a process that has none (`/proc/<pid>/loginuid`).
pub const NO_LOGIN_UID: u32 = u32::MAX;

/// Is `path` (as the kernel reports a cwd, root, descriptor or mapping) the
/// tree or inside it? A path the kernel marks ` (deleted)` still counts.
pub fn under(tree: &[u8], path: &[u8]) -> bool {
    let Some(rest) = path.strip_prefix(tree) else {
        return false;
    };
    rest.is_empty() || rest.starts_with(b"/") || rest == b" (deleted)"
}

/// The path column (the sixth) of a `/proc/<pid>/maps` line, spaces and
/// all; `None` for an anonymous or pseudo mapping (`[stack]`).
pub fn map_path(line: &[u8]) -> Option<&[u8]> {
    let mut rest = line;
    for _ in 0..5 {
        let start = rest.iter().position(|b| *b != b' ')?;
        rest = &rest[start..];
        let end = rest.iter().position(|b| *b == b' ')?;
        rest = &rest[end..];
    }
    let start = rest.iter().position(|b| *b != b' ')?;
    let path = &rest[start..];
    path.first().is_some_and(|b| *b == b'/').then_some(path)
}

/// What one run was asked: the tree and the pids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub tree: PathBuf,
    pub pids: Vec<u32>,
}

/// Run the scan for the account sudo recorded.
pub fn run(argv: &[OsString], sudo_uid: Option<&str>) -> Result<Vec<u8>, String> {
    if matches!(argv, [flag] if flag == "-h" || flag == "--help") {
        return Ok(help().into_bytes());
    }
    let request = parse_args(argv)?;
    let uid = parse_caller(sudo_uid)?;
    scan(request, uid)
}

#[cfg(target_os = "linux")]
fn scan(request: Request, uid: u32) -> Result<Vec<u8>, String> {
    use std::os::unix::ffi::OsStrExt;

    match own_uid(1) {
        Some(0) => {}
        Some(_) => return Err("must run as root, through `sudo -n`".to_string()),
        None => return Err("cannot read this process's own uid from /proc".to_string()),
    }
    check_login_uid(uid, own_login_uid())?;
    let identity = owned_tree(&request.tree, uid)?;
    let mut out = Vec::new();
    for pid in request.pids {
        scan_one(pid, uid, request.tree.as_os_str().as_bytes(), &mut out);
    }
    if owned_tree(&request.tree, uid)? != identity {
        return Err("--tree changed during the scan".to_string());
    }
    Ok(out)
}

#[cfg(not(target_os = "linux"))]
fn scan(_request: Request, _uid: u32) -> Result<Vec<u8>, String> {
    Err("process inspection is only available on Linux".to_string())
}

#[cfg(target_os = "linux")]
fn owned_tree(path: &Path, uid: u32) -> Result<(u64, u64), String> {
    use std::os::unix::fs::MetadataExt;

    let refused = || "--tree must be a canonical directory owned by SUDO_UID".to_string();
    let canonical = path.canonicalize().map_err(|_| refused())?;
    if canonical.as_os_str() != path.as_os_str() {
        return Err(refused());
    }
    let meta = std::fs::symlink_metadata(path).map_err(|_| refused())?;
    if !meta.is_dir() || meta.uid() != uid {
        return Err(refused());
    }
    Ok((meta.dev(), meta.ino()))
}

fn help() -> String {
    format!(
        "ckpt-holder-scan --tree PATH PID...\n\n\
         Read-only helper for `ckpt ws reclaim --stale --sudo-scan`. Run as root\n\
         through `sudo -n`; for each given process of the account in SUDO_UID,\n\
         says whether it holds PATH. PATH must be a canonical directory owned by\n\
         SUDO_UID. Give at most {MAX_PIDS} distinct pids.\n"
    )
}

/// `--tree <absolute path>` first, then plain decimal pids (no sign, no
/// leading zero, not 0), at least one.
pub fn parse_args(argv: &[OsString]) -> Result<Request, String> {
    let (tree, pids) = match argv {
        [flag, tree, pids @ ..] if flag == "--tree" => (tree, pids),
        _ => return Err("usage: ckpt-holder-scan --tree PATH PID...".to_string()),
    };
    let raw_tree = tree.as_encoded_bytes();
    if !raw_tree.starts_with(b"/") || raw_tree.ends_with(b"/") {
        return Err(format!(
            "--tree must be an absolute path other than /: {tree:?}"
        ));
    }
    Ok(Request {
        tree: PathBuf::from(tree),
        pids: parse_pids(pids)?,
    })
}

/// Every argument must be a plain decimal pid and there must be at least
/// one.
pub fn parse_pids(argv: &[OsString]) -> Result<Vec<u32>, String> {
    if argv.is_empty() {
        return Err("give at least one pid".to_string());
    }
    if argv.len() > MAX_PIDS {
        return Err(format!("at most {MAX_PIDS} pids"));
    }
    let mut seen = std::collections::HashSet::with_capacity(argv.len());
    argv.iter()
        .map(|arg| {
            let raw = arg.as_encoded_bytes();
            let plain =
                raw.first().is_some_and(|b| *b != b'0') && raw.iter().all(u8::is_ascii_digit);
            let pid = arg.to_str().and_then(|s| s.parse::<u32>().ok());
            match pid {
                Some(pid) if plain && seen.insert(pid) => Ok(pid),
                Some(pid) if plain => Err(format!("duplicate pid: {pid}")),
                _ => Err(format!("not a pid: {arg:?}")),
            }
        })
        .collect()
}

/// The non-root caller sudo recorded.
fn parse_caller(sudo_uid: Option<&str>) -> Result<u32, String> {
    let raw = sudo_uid.ok_or("SUDO_UID is not set: run this through `sudo -n`")?;
    let uid = raw
        .parse::<u32>()
        .map_err(|_| format!("SUDO_UID is not a number: {raw:?}"))?;
    if uid == 0 {
        return Err("SUDO_UID is 0: root does not need this helper".to_string());
    }
    Ok(uid)
}

/// A set audit login uid must agree with `SUDO_UID`; an unset one (no audit
/// session, some service managers) cannot be checked and is accepted.
pub fn check_login_uid(sudo_uid: u32, login_uid: Option<u32>) -> Result<(), String> {
    match login_uid {
        Some(login) if login != NO_LOGIN_UID && login != sudo_uid => Err(format!(
            "SUDO_UID {sudo_uid} is not this session's login uid {login}"
        )),
        _ => Ok(()),
    }
}

/// Field `index` of this process's own `Uid:` line.
#[cfg(target_os = "linux")]
fn own_uid(index: usize) -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status_ids(&status, "Uid:")?.get(index).copied()
}

#[cfg(target_os = "linux")]
fn own_login_uid() -> Option<u32> {
    std::fs::read_to_string("/proc/self/loginuid")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The four ids of the `Uid:` or `Gid:` line of a `/proc/<pid>/status`
/// text (real, effective, saved, filesystem).
pub fn status_ids(status: &str, key: &str) -> Option<[u32; 4]> {
    let line = status.lines().find(|l| l.starts_with(key))?;
    let mut ids = line[key.len()..]
        .split_whitespace()
        .map(|f| f.parse::<u32>());
    let mut out = [0u32; 4];
    for slot in &mut out {
        *slot = ids.next()?.ok()?;
    }
    Some(out)
}

/// The hexadecimal capability set on a `CapPrm:`/`CapEff:` line.
pub fn status_caps(status: &str, key: &str) -> Option<u64> {
    let line = status.lines().find(|l| l.starts_with(key))?;
    u64::from_str_radix(line[key.len()..].trim(), 16).ok()
}

/// The one-letter state on the `State:` line (`R`, `S`, `Z`, ...).
pub fn status_state(status: &str) -> Option<char> {
    let line = status.lines().find(|l| l.starts_with("State:"))?;
    line["State:".len()..].trim().chars().next()
}

/// The start time (field 22) of a `/proc/<pid>/stat` text. The command name
/// in field 2 can hold spaces and parentheses, so fields are counted from
/// the last `)`.
pub fn stat_start_time(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // After the `)` come field 3 (state) onwards; start time is field 22.
    rest.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// Everything that decides whether and how a pid is answered, read
/// together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub uids: [u32; 4],
    pub gids: [u32; 4],
    pub cap_permitted: u64,
    pub cap_effective: u64,
    pub start_time: u64,
    pub zombie: bool,
}

impl Identity {
    #[cfg(any(target_os = "linux", test))]
    fn owned_by(&self, uid: u32) -> bool {
        self.uids == [uid; 4]
    }
}

/// Parse an [`Identity`] from a pid's `status` and `stat` texts.
pub fn identity_of(status: &str, stat: &str) -> Option<Identity> {
    Some(Identity {
        uids: status_ids(status, "Uid:")?,
        gids: status_ids(status, "Gid:")?,
        cap_permitted: status_caps(status, "CapPrm:")?,
        cap_effective: status_caps(status, "CapEff:")?,
        start_time: stat_start_time(stat)?,
        zombie: status_state(status)? == 'Z',
    })
}

/// Who a pid is right now. `None` when it is gone, unreadable or foreign.
#[cfg(target_os = "linux")]
fn identity(dir: &Path, uid: u32) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;

    if std::fs::metadata(dir).ok()?.uid() != uid {
        return None;
    }
    let status = std::fs::read_to_string(dir.join("status")).ok()?;
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    let identity = identity_of(&status, &stat)?;
    identity.owned_by(uid).then_some(identity)
}

/// What looking at one process found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgement {
    /// The process vanished while it was looked at.
    Gone,
    /// Some part could not be read whole: nothing can be said.
    Unreadable,
    /// No live thread of it holds the tree.
    Clear,
    /// The first hold found.
    Holds { how: &'static str, path: Vec<u8> },
}

/// Does the process at `proc_dir` (`/proc/<pid>`) hold `tree`?
///
/// Every live thread is asked, not only the leader: a thread can have a
/// working directory or root of its own (`unshare(CLONE_FS)`) and a
/// descriptor table of its own (`unshare(CLONE_FILES)`), and when the leader
/// exits first (`pthread_exit`) the process reads as a zombie at
/// `/proc/<pid>` while its other threads run on. A thread that has exited is
/// skipped; a process none of whose threads lives holds nothing.
/// Every live thread's descriptors are read (a table of its own can reuse
/// the numbers of the shared one); `maps` is the same for every thread and
/// is read through a live one whose `maps` is not empty. `maps` longer than
/// [`MAX_MAPS_BYTES`] is unreadable, never clear.
#[cfg(target_os = "linux")]
pub fn judge_process(proc_dir: &std::path::Path, tree: &[u8]) -> Judgement {
    inspect_process(proc_dir, |path| under(tree, path))
}

/// Run the same bounded, per-thread inspection for more than one directory.
/// Returning true finishes on that path. A visitor that collects several
/// matches returns false and must still handle an unreadable result.
#[cfg(target_os = "linux")]
pub fn inspect_process(
    proc_dir: &std::path::Path,
    mut matches: impl FnMut(&[u8]) -> bool,
) -> Judgement {
    use std::io::{ErrorKind, Read};
    use std::os::unix::ffi::OsStrExt;
    // NotFound / ESRCH: the thing being read went away.
    let vanished =
        |err: &std::io::Error| err.kind() == ErrorKind::NotFound || err.raw_os_error() == Some(3);
    let tasks = match std::fs::read_dir(proc_dir.join("task")) {
        Ok(tasks) => tasks,
        Err(err) if vanished(&err) => return Judgement::Gone,
        Err(_) => return Judgement::Unreadable,
    };
    let mut task_dirs = Vec::new();
    for task in tasks {
        match task {
            Ok(task) => task_dirs.push(task.path()),
            Err(_) => return Judgement::Unreadable,
        }
    }
    task_dirs.sort();
    let mut maps_read = false;
    'tasks: for task in &task_dirs {
        for how in ["cwd", "root"] {
            match std::fs::read_link(task.join(how)) {
                Ok(target) if matches(target.as_os_str().as_bytes()) => {
                    let path = target.as_os_str().as_bytes().to_vec();
                    return Judgement::Holds { how, path };
                }
                Ok(_) => {}
                // An exited (or zombie leader) thread: nothing more of it.
                Err(err) if vanished(&err) => continue 'tasks,
                Err(_) => return Judgement::Unreadable,
            }
        }
        // Every thread's descriptors are read: a thread with a table of its
        // own (`unshare(CLONE_FILES)`) can hold the same numbers as the
        // others for different files, so equal lists prove nothing.
        let fd_dir = task.join("fd");
        let entries = match std::fs::read_dir(&fd_dir) {
            Ok(entries) => entries,
            Err(err) if vanished(&err) => continue 'tasks,
            Err(_) => return Judgement::Unreadable,
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return Judgement::Unreadable;
            };
            match std::fs::read_link(entry.path()) {
                Ok(target) if matches(target.as_os_str().as_bytes()) => {
                    let path = target.as_os_str().as_bytes().to_vec();
                    return Judgement::Holds { how: "fd", path };
                }
                Ok(_) => {}
                // Closed between the listing and the read: not a hold.
                Err(err) if vanished(&err) => {}
                Err(_) => return Judgement::Unreadable,
            }
        }
        if !maps_read {
            let mut maps = Vec::new();
            let read = std::fs::File::open(task.join("maps"))
                .and_then(|file| file.take(MAX_MAPS_BYTES + 1).read_to_end(&mut maps));
            match read {
                Ok(_) if maps.len() as u64 > MAX_MAPS_BYTES => return Judgement::Unreadable,
                // A thread past `exit_mm` reads an empty `maps` while its
                // cwd and descriptors still answer: that says nothing about
                // the process's mappings, so another live thread is asked.
                Ok(_) if maps.is_empty() => {}
                Ok(_) => {
                    maps_read = true;
                    if let Some(path) = maps
                        .split(|b| *b == b'\n')
                        .filter_map(map_path)
                        .find(|path| matches(path))
                    {
                        return Judgement::Holds {
                            how: "map",
                            path: path.to_vec(),
                        };
                    }
                }
                Err(err) if vanished(&err) => continue 'tasks,
                Err(_) => return Judgement::Unreadable,
            }
        }
    }
    Judgement::Clear
}

#[cfg(target_os = "linux")]
fn scan_one(pid: u32, uid: u32, tree: &[u8], out: &mut Vec<u8>) {
    use std::os::fd::AsRawFd;

    // Use the open proc directory for the whole scan. If the process exits,
    // subsequent reads through it cannot switch to a new process with this pid.
    let Ok(proc) = std::fs::File::open(format!("/proc/{pid}")) else {
        return;
    };
    let dir = PathBuf::from(format!("/proc/self/fd/{}", proc.as_raw_fd()));
    let Some(before) = identity(&dir, uid) else {
        return;
    };
    let kind = match judge_process(&dir, tree) {
        Judgement::Clear => "clear",
        Judgement::Holds { how, .. } => match how {
            "cwd" => "hold-cwd",
            "root" => "hold-root",
            "fd" => "hold-fd",
            _ => "hold-map",
        },
        Judgement::Gone | Judgement::Unreadable => return,
    };
    if identity(&dir, uid).as_ref() == Some(&before) {
        out.extend_from_slice(format!("{pid}\0{kind}\0\0").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    const STATUS: &str = "Name:\tsh\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n\
                          Gid:\t1000\t1000\t1000\t1000\nCapPrm:\t0000000000000000\n\
                          CapEff:\t0000000000000000\n";

    fn stat_with_start(start: u64) -> String {
        let mut fields: Vec<String> = (3..=30).map(|n| n.to_string()).collect();
        fields[0] = "S".to_string();
        fields[22 - 3] = start.to_string();
        format!("42 (sh) {}", fields.join(" "))
    }

    #[test]
    fn under_matches_the_tree_and_its_contents_only() {
        let tree = b"/w/agent-1";
        assert!(under(tree, b"/w/agent-1"));
        assert!(under(tree, b"/w/agent-1/src/lib.rs"));
        assert!(under(tree, b"/w/agent-1/x (deleted)"));
        assert!(under(tree, b"/w/agent-1 (deleted)"));
        assert!(!under(tree, b"/w/agent-10"));
        assert!(!under(tree, b"/w/agent-1x/y"));
        assert!(!under(tree, b"/w/agent-1 copy/y"));
        assert!(!under(tree, b"/w"));
        assert!(!under(tree, b"/"));
    }

    #[test]
    fn map_path_reads_the_sixth_column_spaces_and_all() {
        let line = b"7f1c2a000000-7f1c2a021000 r--p 00000000 103:02 1311 /w/a b/lib.so";
        assert_eq!(map_path(line), Some(&b"/w/a b/lib.so"[..]));
        let padded = b"55d0 rw-p 00000000 00:00 0                          /w/t/x (deleted)";
        assert_eq!(map_path(padded), Some(&b"/w/t/x (deleted)"[..]));
        assert_eq!(map_path(b"7ffd-7ffe rw-p 00000000 00:00 0 [stack]"), None);
        assert_eq!(map_path(b"7ffd-7ffe rw-p 00000000 00:00 0"), None);
        assert_eq!(map_path(b""), None);
    }

    #[test]
    fn argv_is_a_tree_then_plain_decimal_pids() {
        assert_eq!(
            parse_args(&args(&["--tree", "/w/a", "1", "4323"])).unwrap(),
            Request {
                tree: PathBuf::from("/w/a"),
                pids: vec![1, 4323]
            }
        );
        for bad in [
            &["1", "2"][..],
            &["--tree", "/w/a"],
            &["--tree", "w/a", "1"],
            &["--tree", "/", "1"],
            &["--tree", "/w/a/", "1"],
            &["--tree", "/w/a", "1", "1"],
            &["--tree"],
            &[],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?} was accepted");
        }
        for bad in [
            "",
            "0",
            "01",
            "+5",
            "-5",
            "5 ",
            "0x10",
            "4294967296",
            "1;id",
            "$(id)",
        ] {
            assert!(
                parse_pids(&args(&["7", bad])).is_err(),
                "{bad:?} was accepted"
            );
        }
        let many: Vec<OsString> = (1..=MAX_PIDS + 1).map(|p| p.to_string().into()).collect();
        assert!(parse_pids(&many).is_err());
    }

    #[test]
    fn the_caller_comes_from_sudo_and_is_never_root() {
        assert_eq!(parse_caller(Some("1000")).unwrap(), 1000);
        assert!(parse_caller(None).is_err());
        assert!(parse_caller(Some("alice")).is_err());
        assert!(parse_caller(Some("0")).is_err());
    }

    #[test]
    fn a_set_login_uid_must_agree_with_sudo_uid() {
        assert!(check_login_uid(1000, Some(1000)).is_ok());
        assert!(check_login_uid(1000, Some(NO_LOGIN_UID)).is_ok());
        assert!(check_login_uid(1000, None).is_ok());
        assert!(check_login_uid(1000, Some(1001)).is_err());
    }

    #[test]
    fn status_fields_parse() {
        assert_eq!(status_ids(STATUS, "Uid:"), Some([1000; 4]));
        assert_eq!(status_ids("Uid:\t1000\t0\n", "Uid:"), None);
        assert_eq!(status_caps(STATUS, "CapPrm:"), Some(0));
        assert_eq!(
            status_caps("CapEff:\t0000000800000000\n", "CapEff:"),
            Some(0x8_0000_0000)
        );
        assert_eq!(status_state(STATUS), Some('S'));
    }

    #[test]
    fn start_time_is_counted_from_the_last_parenthesis() {
        let mut fields: Vec<String> = (3..=30).map(|n| n.to_string()).collect();
        fields[0] = "S".to_string();
        let stat = format!("42 (we ird) name) {}", fields.join(" "));
        assert_eq!(stat_start_time(&stat), Some(22));
    }

    #[test]
    fn all_of_the_process_uids_must_match_the_caller() {
        let id = |status: &str| identity_of(status, &stat_with_start(7)).unwrap();
        assert!(id(STATUS).owned_by(1000));
        assert!(!id(STATUS).owned_by(1001));
        let setuid = id(&STATUS.replace("Uid:\t1000\t1000\t1000\t1000", "Uid:\t1000\t0\t0\t0"));
        assert!(!setuid.owned_by(1000));
    }

    #[test]
    fn a_changed_start_time_is_a_different_process() {
        let a = identity_of(STATUS, &stat_with_start(7)).unwrap();
        let b = identity_of(STATUS, &stat_with_start(8)).unwrap();
        assert_ne!(a, b);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_identity_is_readable() {
        let id = identity(Path::new("/proc/self"), own_uid(1).unwrap()).expect("own /proc entry");
        assert!(id.start_time > 0);
        assert!(!id.zombie);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn not_root_refuses_before_reading_anything() {
        if own_uid(1) == Some(0) {
            return;
        }
        let err = run(&args(&["--tree", "/w", "1"]), Some("1000")).unwrap_err();
        assert!(err.contains("must run as root"), "{err}");
    }
}
