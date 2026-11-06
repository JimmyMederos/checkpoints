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
//! instead of running `/bin/sh -c <script>` as root, which no sudoers rule
//! can narrow. What it does as root is therefore its whole contract:
//!
//! - it only reads `/proc`: no writes, no other files, no environment beyond
//!   `SUDO_UID` and `SUDO_GID` (which sudo sets and the caller cannot), no
//!   subprocesses;
//! - it answers only for the caller's own processes: every uid (real,
//!   effective, saved, filesystem) is `SUDO_UID`. A setuid program the
//!   caller started (`passwd`, `su`, `sudo` at its prompt) and every other
//!   account's process print nothing, which `ckpt` reads as cannot tell;
//! - it prints a verdict, not the process's files: `clear`, or the first
//!   way it holds the tree (`hold-cwd`, `hold-root`, `hold-fd`, `hold-map`).
//!   The path under the tree comes with it only when the kernel would show
//!   the caller that path anyway if the process were dumpable (every gid is
//!   `SUDO_GID` and it holds no capabilities); for a setgid or capability
//!   process the answer is the bare verdict;
//! - `SUDO_UID` 0 is refused, and so is a `SUDO_UID` that disagrees with
//!   this process's audit login uid when one is set: under a wrapper that
//!   lets the caller set the environment, the caller cannot pose as root or
//!   as another logged-in account;
//! - a pid reused while it is read is never answered for under the old
//!   process's name: its credentials and start time are read before and
//!   after, and any difference prints nothing;
//! - a pid is answered whole or not at all: a descriptor list, link or
//!   `maps` file that cannot be read whole (or a `maps` over
//!   [`MAX_MAPS_BYTES`]) prints nothing for it (cannot tell), never `clear`;
//! - argv is `--tree <absolute path>` and at most [`MAX_PIDS`] decimal pids,
//!   and nothing else; anything else refuses the whole run before anything
//!   is read.
//!
//! Output, per answered pid, is `pid NUL kind NUL path NUL` (the path empty
//! when not shown, and for `clear`). Every live thread is asked (see
//! [`judge_process`]); a process none of whose threads lives is `clear`.
//!
//! [`under`] and [`map_path`] are shared with `ckpt`'s own unprivileged scan,
//! so both judge "holds the tree" by the same rule.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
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

/// Who ran sudo: the uid and gid sudo recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
}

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
    pub tree: Vec<u8>,
    pub pids: Vec<u32>,
}

/// Run the scan for `argv` on behalf of the account in `sudo_uid` /
/// `sudo_gid`. `Err` refuses the whole run: wrong argv, not run through
/// sudo, or not running as root.
pub fn run(
    argv: &[String],
    sudo_uid: Option<&str>,
    sudo_gid: Option<&str>,
) -> Result<Vec<u8>, String> {
    if argv.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(help().into_bytes());
    }
    let request = parse_args(argv)?;
    let caller = parse_caller(sudo_uid, sudo_gid)?;
    match own_uid(1) {
        Some(0) => {}
        Some(_) => return Err("must run as root, through `sudo -n`".to_string()),
        None => return Err("cannot read this process's own uid from /proc".to_string()),
    }
    check_login_uid(caller.uid, own_login_uid())?;
    let mut out = Vec::new();
    for pid in request.pids {
        scan_one(pid, caller, &request.tree, &mut out);
    }
    Ok(out)
}

fn help() -> String {
    format!(
        "ckpt-holder-scan --tree PATH PID...\n\n\
         Read-only helper for `ckpt ws reclaim --stale --sudo-scan`. Run as root\n\
         through `sudo -n`; for each given process of the account in SUDO_UID,\n\
         says whether it holds PATH (its cwd, root, an open file or a mapping\n\
         under it), and nothing for any other process. At most {MAX_PIDS} pids.\n"
    )
}

/// `--tree <absolute path>` first, then plain decimal pids (no sign, no
/// leading zero, not 0), at least one.
pub fn parse_args(argv: &[String]) -> Result<Request, String> {
    let (tree, pids) = match argv {
        [flag, tree, pids @ ..] if flag == "--tree" => (tree, pids),
        _ => return Err("usage: ckpt-holder-scan --tree PATH PID...".to_string()),
    };
    if !tree.starts_with('/') || tree.len() < 2 || tree.ends_with('/') {
        return Err(format!(
            "--tree must be an absolute path other than /: {tree:?}"
        ));
    }
    Ok(Request {
        tree: tree.as_bytes().to_vec(),
        pids: parse_pids(pids)?,
    })
}

/// Every argument must be a plain decimal pid and there must be at least
/// one.
pub fn parse_pids(argv: &[String]) -> Result<Vec<u32>, String> {
    if argv.is_empty() {
        return Err("give at least one pid".to_string());
    }
    if argv.len() > MAX_PIDS {
        return Err(format!("at most {MAX_PIDS} pids"));
    }
    argv.iter()
        .map(|arg| {
            let plain =
                !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_digit()) && !arg.starts_with('0');
            match arg.parse::<u32>() {
                Ok(pid) if plain => Ok(pid),
                _ => Err(format!("not a pid: {arg:?}")),
            }
        })
        .collect()
}

/// The caller sudo recorded. Root is refused: root needs no helper, and a
/// wrapper that passes the caller's environment through must not turn this
/// into a reader of every root process.
pub fn parse_caller(sudo_uid: Option<&str>, sudo_gid: Option<&str>) -> Result<Caller, String> {
    let id = |name: &str, raw: Option<&str>| -> Result<u32, String> {
        let raw = raw.ok_or(format!("{name} is not set: run this through `sudo -n`"))?;
        raw.parse::<u32>()
            .map_err(|_| format!("{name} is not a number: {raw:?}"))
    };
    let caller = Caller {
        uid: id("SUDO_UID", sudo_uid)?,
        gid: id("SUDO_GID", sudo_gid)?,
    };
    if caller.uid == 0 {
        return Err("SUDO_UID is 0: root does not need this helper".to_string());
    }
    Ok(caller)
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
fn own_uid(index: usize) -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status_ids(&status, "Uid:")?.get(index).copied()
}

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
    /// Is this the caller's own process (every uid is the caller's)? Only
    /// those are answered.
    pub fn owned_by(&self, caller: Caller) -> bool {
        self.uids.iter().all(|u| *u == caller.uid)
    }

    /// Would the kernel show the caller this process's files if it were
    /// dumpable (ptrace_may_access: all uids and gids match, and no
    /// capabilities the caller lacks)? Only then is the path printed.
    pub fn paths_visible_to(&self, caller: Caller) -> bool {
        self.owned_by(caller)
            && self.gids.iter().all(|g| *g == caller.gid)
            && self.cap_permitted == 0
            && self.cap_effective == 0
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

/// How a process holds the tree: the first hold found, or none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clear,
    Holds { how: &'static str, path: Vec<u8> },
}

/// The record for `pid`'s verdict; the path only when `show_path`.
pub fn record(pid: u32, verdict: &Verdict, show_path: bool) -> Vec<u8> {
    let (kind, path): (&str, &[u8]) = match verdict {
        Verdict::Clear => ("clear", b""),
        Verdict::Holds { how, path } => {
            let kind = match *how {
                "cwd" => "hold-cwd",
                "root" => "hold-root",
                "fd" => "hold-fd",
                _ => "hold-map",
            };
            (kind, if show_path { path } else { b"" })
        }
    };
    let mut out = Vec::new();
    out.extend_from_slice(pid.to_string().as_bytes());
    out.push(0);
    out.extend_from_slice(kind.as_bytes());
    out.push(0);
    out.extend_from_slice(path);
    out.push(0);
    out
}

/// Who a pid is right now. `None` when it is gone or unreadable.
#[cfg(target_os = "linux")]
fn identity(pid: u32) -> Option<Identity> {
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let status = std::fs::read_to_string(dir.join("status")).ok()?;
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    identity_of(&status, &stat)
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
                Ok(target) if under(tree, target.as_os_str().as_bytes()) => {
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
                Ok(target) if under(tree, target.as_os_str().as_bytes()) => {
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
                        .find(|path| under(tree, path))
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
fn scan_one(pid: u32, caller: Caller, tree: &[u8], out: &mut Vec<u8>) {
    let Some(before) = identity(pid) else {
        return;
    };
    if !before.owned_by(caller) {
        return;
    }
    let verdict = match judge_process(&PathBuf::from(format!("/proc/{pid}")), tree) {
        Judgement::Clear => Verdict::Clear,
        Judgement::Holds { how, path } => Verdict::Holds { how, path },
        Judgement::Gone | Judgement::Unreadable => return,
    };
    // A pid that exited and was reused, or changed credentials, while it was
    // read must not lend its answer to the process it was before.
    if identity(pid).is_some_and(|after| after == before) {
        out.extend_from_slice(&record(pid, &verdict, before.paths_visible_to(caller)));
    }
}

/// Linux only: elsewhere there is no `/proc` to read, and [`run`] refuses
/// before it gets here (the effective uid cannot be read).
#[cfg(not(target_os = "linux"))]
fn scan_one(_pid: u32, _caller: Caller, _tree: &[u8], _out: &mut Vec<u8>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    const STATUS: &str = "Name:\tsh\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n\
                          Gid:\t1000\t1000\t1000\t1000\nCapPrm:\t0000000000000000\n\
                          CapEff:\t0000000000000000\n";

    const CALLER: Caller = Caller {
        uid: 1000,
        gid: 1000,
    };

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
                tree: b"/w/a".to_vec(),
                pids: vec![1, 4323]
            }
        );
        for bad in [
            &["1", "2"][..],
            &["--tree", "/w/a"],
            &["--tree", "w/a", "1"],
            &["--tree", "/", "1"],
            &["--tree", "/w/a/", "1"],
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
        let many: Vec<String> = (1..=MAX_PIDS as u32 + 1).map(|p| p.to_string()).collect();
        assert!(parse_pids(&many).is_err());
    }

    #[test]
    fn the_caller_comes_from_sudo_and_is_never_root() {
        assert_eq!(parse_caller(Some("1000"), Some("1000")).unwrap(), CALLER);
        assert!(parse_caller(None, Some("1000")).is_err());
        assert!(parse_caller(Some("1000"), None).is_err());
        assert!(parse_caller(Some("jimmy"), Some("1000")).is_err());
        assert!(parse_caller(Some("0"), Some("0")).is_err());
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
    fn the_callers_own_processes_are_answered_and_paths_shown_only_as_the_kernel_would() {
        let id = |status: &str| identity_of(status, &stat_with_start(7)).unwrap();
        let plain = id(STATUS);
        assert!(plain.owned_by(CALLER) && plain.paths_visible_to(CALLER));
        // ssh-agent on Ubuntu: setgid _ssh. Answered, path not shown.
        let setgid = id(&STATUS.replace(
            "Gid:\t1000\t1000\t1000\t1000",
            "Gid:\t1000\t1000\t102\t1000",
        ));
        assert!(setgid.owned_by(CALLER) && !setgid.paths_visible_to(CALLER));
        // systemd --user: an ambient CAP_WAKE_ALARM. Answered, path not shown.
        let caps = id(&STATUS
            .replace("CapPrm:\t0000000000000000", "CapPrm:\t0000000800000000")
            .replace("CapEff:\t0000000000000000", "CapEff:\t0000000800000000"));
        assert!(caps.owned_by(CALLER) && !caps.paths_visible_to(CALLER));
        // setuid root (passwd, su, sudo at its prompt): not answered at all.
        let setuid = id(&STATUS.replace("Uid:\t1000\t1000\t1000\t1000", "Uid:\t1000\t0\t0\t0"));
        assert!(!setuid.owned_by(CALLER));
        // Another account entirely.
        assert!(!plain.owned_by(Caller {
            uid: 1001,
            gid: 1001
        }));
    }

    #[test]
    fn a_changed_start_time_is_a_different_process() {
        let a = identity_of(STATUS, &stat_with_start(7)).unwrap();
        let b = identity_of(STATUS, &stat_with_start(8)).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn records_carry_the_path_only_when_shown() {
        let holds = Verdict::Holds {
            how: "fd",
            path: b"/w/a/db.bin".to_vec(),
        };
        assert_eq!(
            record(9, &holds, true),
            b"9\0hold-fd\0/w/a/db.bin\0".to_vec()
        );
        assert_eq!(record(9, &holds, false), b"9\0hold-fd\0\0".to_vec());
        assert_eq!(record(9, &Verdict::Clear, true), b"9\0clear\0\0".to_vec());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_identity_is_readable() {
        let id = identity(std::process::id()).expect("own /proc entry");
        assert!(id.start_time > 0);
        assert!(!id.zombie);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn not_root_refuses_before_reading_anything() {
        if own_uid(1) == Some(0) {
            return;
        }
        let err = run(&args(&["--tree", "/w", "1"]), Some("1000"), Some("1000")).unwrap_err();
        assert!(err.contains("must run as root"), "{err}");
    }
}
