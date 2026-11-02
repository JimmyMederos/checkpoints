//! The privileged half of `ckpt ws reclaim --stale --sudo-scan`.
//!
//! Some of a user's own processes mark themselves not dumpable (`ssh-agent`,
//! `systemd --user`, Codex while it works). Their `/proc/<pid>/{cwd,root,fd,
//! maps}` cannot be read without privilege, so the stale reclaim cannot tell
//! whether they use a tree. This executable reads exactly those links for
//! the pids it is given and prints them for `ckpt` to judge.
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
//! - it reports a process only when the kernel would let the caller inspect
//!   it if it were dumpable: every uid (real, effective, saved, filesystem)
//!   is `SUDO_UID`, every gid is `SUDO_GID`, and it holds no capabilities.
//!   A setuid, setgid or file-capability program the caller started
//!   (`passwd`, `su`, `sudo` at its prompt, `ping`) prints nothing, and so
//!   does every other account's process. The dumpable flag is the only
//!   check it skips;
//! - `SUDO_UID` 0 is refused, and so is a `SUDO_UID` that disagrees with
//!   this process's audit login uid when one is set: under a wrapper that
//!   lets the caller set the environment, the caller cannot pose as root or
//!   as another logged-in account;
//! - a pid reused while it is read is never reported under the old
//!   process's name: its credentials and start time are read before and
//!   after, and any difference discards what was read;
//! - a pid is reported whole or not at all. A descriptor list that cannot be
//!   read, a `maps` file that cannot be read or is longer than
//!   [`MAX_MAPS_BYTES`], or a link that cannot be read while the process
//!   still runs prints nothing for that pid, which `ckpt` reads as cannot
//!   tell (it never reads a partial answer as "holds nothing");
//! - argv is a list of at most [`MAX_PIDS`] decimal pids and nothing else;
//!   anything else refuses the whole run before anything is read, and a run
//!   whose output would pass [`MAX_OUTPUT_BYTES`] refuses whole.
//!
//! Output, per reported pid, is `pid NUL kind NUL text NUL` where kind is
//! `cwd`, `root`, `fd` (one record per descriptor) or `maps` (the whole
//! file): the format of the shell scan it replaces, so `ckpt` parses both
//! the same way. A zombie holds nothing and is reported with an empty `maps`
//! record only.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
use std::path::PathBuf;

/// The most pids one run accepts; a scan names the user's uninspectable
/// processes, a handful in practice.
pub const MAX_PIDS: usize = 4096;

/// The most bytes read from one `maps` file. A longer one makes its pid
/// unreported (cannot tell), never partly reported.
pub const MAX_MAPS_BYTES: u64 = 64 << 20;

/// The most bytes one run prints. A run that would print more refuses
/// whole (cannot tell for every pid).
pub const MAX_OUTPUT_BYTES: usize = 256 << 20;

/// The audit login uid of a process that has none (`/proc/<pid>/loginuid`).
pub const NO_LOGIN_UID: u32 = u32::MAX;

/// Who ran sudo: the uid and gid sudo recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
}

/// Run the scan for `argv` (pids) on behalf of the account in `sudo_uid` /
/// `sudo_gid`. `Err` refuses the whole run: wrong argv, not run through
/// sudo, not running as root, or too much output.
pub fn run(
    argv: &[String],
    sudo_uid: Option<&str>,
    sudo_gid: Option<&str>,
) -> Result<Vec<u8>, String> {
    if argv.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(help().into_bytes());
    }
    let pids = parse_pids(argv)?;
    let caller = parse_caller(sudo_uid, sudo_gid)?;
    match own_uid(1) {
        Some(0) => {}
        Some(_) => return Err("must run as root, through `sudo -n`".to_string()),
        None => return Err("cannot read this process's own uid from /proc".to_string()),
    }
    check_login_uid(caller.uid, own_login_uid())?;
    let mut out = Vec::new();
    for pid in pids {
        scan_one(pid, caller, &mut out);
        if out.len() > MAX_OUTPUT_BYTES {
            return Err(format!("more than {MAX_OUTPUT_BYTES} bytes of output"));
        }
    }
    Ok(out)
}

fn help() -> String {
    format!(
        "ckpt-holder-scan PID...\n\n\
         Read-only helper for `ckpt ws reclaim --stale --sudo-scan`. Run as root\n\
         through `sudo -n`; prints the cwd, root, open files and mappings of the\n\
         given processes that the account in SUDO_UID/SUDO_GID could inspect if\n\
         they were dumpable, and nothing for any other process. At most\n\
         {MAX_PIDS} pids.\n"
    )
}

/// Every argument must be a plain decimal pid (no sign, no leading zero, not
/// 0) and there must be at least one.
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

/// Everything that decides whether a pid may be reported, read together.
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
    /// Would the kernel let `caller` inspect this process if it were
    /// dumpable? (ptrace_may_access: all uids and gids match, and the
    /// target's permitted capabilities are a subset of the caller's, which
    /// are none.)
    pub fn inspectable_by(&self, caller: Caller) -> bool {
        self.uids.iter().all(|u| *u == caller.uid)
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

/// Who a pid is right now. `None` when it is gone or unreadable.
#[cfg(target_os = "linux")]
fn identity(pid: u32) -> Option<Identity> {
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let status = std::fs::read_to_string(dir.join("status")).ok()?;
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    identity_of(&status, &stat)
}

#[cfg(target_os = "linux")]
fn record(out: &mut Vec<u8>, pid: u32, kind: &str, text: &[u8]) {
    out.extend_from_slice(pid.to_string().as_bytes());
    out.push(0);
    out.extend_from_slice(kind.as_bytes());
    out.push(0);
    out.extend_from_slice(text);
    out.push(0);
}

/// Everything `pid` holds, or `None` when any part could not be read whole.
#[cfg(target_os = "linux")]
fn read_holdings(pid: u32) -> Option<Vec<u8>> {
    use std::io::{ErrorKind, Read};
    use std::os::unix::ffi::OsStrExt;
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let mut mine = Vec::new();
    for kind in ["cwd", "root"] {
        let target = std::fs::read_link(dir.join(kind)).ok()?;
        record(&mut mine, pid, kind, target.as_os_str().as_bytes());
    }
    for entry in std::fs::read_dir(dir.join("fd")).ok()? {
        let entry = entry.ok()?;
        match std::fs::read_link(entry.path()) {
            Ok(target) => record(&mut mine, pid, "fd", target.as_os_str().as_bytes()),
            // Closed between the listing and the read: it holds nothing.
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    let mut maps = Vec::new();
    std::fs::File::open(dir.join("maps"))
        .ok()?
        .take(MAX_MAPS_BYTES + 1)
        .read_to_end(&mut maps)
        .ok()?;
    if maps.len() as u64 > MAX_MAPS_BYTES {
        return None;
    }
    record(&mut mine, pid, "maps", &maps);
    Some(mine)
}

#[cfg(target_os = "linux")]
fn scan_one(pid: u32, caller: Caller, out: &mut Vec<u8>) {
    let Some(before) = identity(pid) else {
        return;
    };
    if !before.inspectable_by(caller) {
        return;
    }
    let mine = if before.zombie {
        // A zombie has released its files and mappings.
        let mut empty = Vec::new();
        record(&mut empty, pid, "maps", b"");
        Some(empty)
    } else {
        read_holdings(pid)
    };
    // A pid that exited and was reused, or changed credentials, while it was
    // read must not lend what was read to the process it was before.
    if let Some(mine) = mine {
        if identity(pid).is_some_and(|after| after == before) {
            out.extend_from_slice(&mine);
        }
    }
}

/// Linux only: elsewhere there is no `/proc` to read, and [`run`] refuses
/// before it gets here (the effective uid cannot be read).
#[cfg(not(target_os = "linux"))]
fn scan_one(_pid: u32, _caller: Caller, _out: &mut Vec<u8>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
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
    fn only_plain_decimal_pids_are_accepted() {
        assert_eq!(
            parse_pids(&args(&["1", "4323", "4294967295"])).unwrap(),
            vec![1, 4323, u32::MAX]
        );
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
        assert!(parse_pids(&[]).is_err());
        let many: Vec<String> = (1..=MAX_PIDS as u32 + 1).map(|p| p.to_string()).collect();
        assert!(parse_pids(&many).is_err());
    }

    #[test]
    fn the_caller_comes_from_sudo_and_is_never_root() {
        assert_eq!(
            parse_caller(Some("1000"), Some("1000")).unwrap(),
            Caller {
                uid: 1000,
                gid: 1000
            }
        );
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
            status_caps("CapEff:\t0000000000002000\n", "CapEff:"),
            Some(0x2000)
        );
        assert_eq!(status_state(STATUS), Some('S'));
    }

    #[test]
    fn start_time_is_counted_from_the_last_parenthesis() {
        // A command name with spaces and a `)` must not shift the fields.
        let mut fields: Vec<String> = (3..=30).map(|n| n.to_string()).collect();
        fields[0] = "S".to_string();
        let stat = format!("42 (we ird) name) {}", fields.join(" "));
        assert_eq!(stat_start_time(&stat), Some(22));
    }

    #[test]
    fn only_what_the_kernel_would_show_the_caller_is_inspectable() {
        let caller = Caller {
            uid: 1000,
            gid: 1000,
        };
        let plain = identity_of(STATUS, &stat_with_start(7)).unwrap();
        assert!(plain.inspectable_by(caller));
        // setuid root (passwd, su, sudo at its prompt): effective uid 0.
        let setuid = STATUS.replace("Uid:\t1000\t1000\t1000\t1000", "Uid:\t1000\t0\t0\t0");
        assert!(!identity_of(&setuid, &stat_with_start(7))
            .unwrap()
            .inspectable_by(caller));
        // setgid (crontab, a newgrp shell): another group.
        let setgid = STATUS.replace("Gid:\t1000\t1000\t1000\t1000", "Gid:\t1000\t104\t104\t104");
        assert!(!identity_of(&setgid, &stat_with_start(7))
            .unwrap()
            .inspectable_by(caller));
        // File capabilities (ping): permitted capabilities.
        let caps = STATUS.replace("CapPrm:\t0000000000000000", "CapPrm:\t0000000000002000");
        assert!(!identity_of(&caps, &stat_with_start(7))
            .unwrap()
            .inspectable_by(caller));
        // Another account entirely.
        assert!(!plain.inspectable_by(Caller {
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

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_identity_is_readable() {
        let me = std::process::id();
        let id = identity(me).expect("own /proc entry");
        assert!(id.start_time > 0);
        assert!(!id.zombie);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn not_root_refuses_before_reading_anything() {
        if own_uid(1) == Some(0) {
            return;
        }
        let err = run(&args(&["1"]), Some("1000"), Some("1000")).unwrap_err();
        assert!(err.contains("must run as root"), "{err}");
    }
}
