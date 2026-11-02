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
//!   `SUDO_UID`, no subprocesses;
//! - it reports a process only when that process's real uid is `SUDO_UID`,
//!   the account that ran sudo. Another account's processes (root's
//!   included) print nothing, so the helper discloses nothing the caller
//!   could not learn about its own processes;
//! - a pid reused while it is read is never reported under the old
//!   process's name: the uid and the start time are read before and after,
//!   and any difference discards what was read;
//! - argv is a list of decimal pids and nothing else; anything else refuses
//!   the whole run before anything is read.
//!
//! Output, per reported pid, is `pid NUL kind NUL text NUL` where kind is
//! `cwd`, `root`, `fd` (one record per descriptor) or `maps` (the whole
//! file): the format of the shell scan it replaces, so `ckpt` parses both
//! the same way. A pid that exits meanwhile, or is not the caller's, prints
//! nothing.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
use std::path::PathBuf;

/// The most pids one run accepts; a scan names the user's uninspectable
/// processes, a handful in practice.
pub const MAX_PIDS: usize = 65_536;

/// The most bytes read from one `maps` file. A process with more mappings
/// than this is reported with the first part only, which can only miss a
/// hold, never invent one; `ckpt` reads a partial answer as no hold found in
/// that part, and the content comparison at purge time remains.
pub const MAX_MAPS_BYTES: u64 = 64 << 20;

/// Run the scan for `argv` (pids) on behalf of `sudo_uid`. `Err` refuses the
/// whole run: wrong argv, not run through sudo, or not running as root.
pub fn run(argv: &[String], sudo_uid: Option<&str>) -> Result<Vec<u8>, String> {
    if argv.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(help().into_bytes());
    }
    let pids = parse_pids(argv)?;
    let uid = parse_uid(sudo_uid)?;
    match effective_uid() {
        Some(0) => {}
        Some(_) => return Err("must run as root, through `sudo -n`".to_string()),
        None => return Err("cannot read this process's own uid from /proc".to_string()),
    }
    let mut out = Vec::new();
    for pid in pids {
        scan_one(pid, uid, &mut out);
    }
    Ok(out)
}

fn help() -> String {
    format!(
        "ckpt-holder-scan PID...\n\n\
         Read-only helper for `ckpt ws reclaim --stale --sudo-scan`. Run as root\n\
         through `sudo -n`; prints the cwd, root, open files and mappings of the\n\
         given processes that belong to the account in SUDO_UID, and nothing for\n\
         any other process. At most {MAX_PIDS} pids.\n"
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

fn parse_uid(sudo_uid: Option<&str>) -> Result<u32, String> {
    let raw = sudo_uid.ok_or("SUDO_UID is not set: run this through `sudo -n`")?;
    raw.parse::<u32>()
        .map_err(|_| format!("SUDO_UID is not a uid: {raw:?}"))
}

/// The effective uid of this process, from `/proc/self/status`.
fn effective_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status_uid(&status, 1)
}

/// Field `index` of the `Uid:` line of a `/proc/<pid>/status` text (0 real,
/// 1 effective, 2 saved, 3 filesystem).
pub fn status_uid(status: &str, index: usize) -> Option<u32> {
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    line["Uid:".len()..]
        .split_whitespace()
        .nth(index)?
        .parse()
        .ok()
}

/// The start time (field 22) of a `/proc/<pid>/stat` text. The command name
/// in field 2 can hold spaces and parentheses, so fields are counted from
/// the last `)`.
pub fn stat_start_time(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // After the `)` come field 3 (state) onwards; start time is field 22.
    rest.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// Who a pid is right now: its real uid and start time. `None` when it is
/// gone or unreadable.
#[cfg(target_os = "linux")]
fn identity(pid: u32) -> Option<(u32, u64)> {
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let status = std::fs::read_to_string(dir.join("status")).ok()?;
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    Some((status_uid(&status, 0)?, stat_start_time(&stat)?))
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

#[cfg(target_os = "linux")]
fn scan_one(pid: u32, uid: u32, out: &mut Vec<u8>) {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    let Some(before) = identity(pid) else {
        return;
    };
    if before.0 != uid {
        return;
    }
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let mut mine = Vec::new();
    for kind in ["cwd", "root"] {
        if let Ok(target) = std::fs::read_link(dir.join(kind)) {
            record(&mut mine, pid, kind, target.as_os_str().as_bytes());
        }
    }
    if let Ok(entries) = std::fs::read_dir(dir.join("fd")) {
        for entry in entries.flatten() {
            if let Ok(target) = std::fs::read_link(entry.path()) {
                record(&mut mine, pid, "fd", target.as_os_str().as_bytes());
            }
        }
    }
    if let Ok(file) = std::fs::File::open(dir.join("maps")) {
        let mut maps = Vec::new();
        if file.take(MAX_MAPS_BYTES).read_to_end(&mut maps).is_ok() {
            record(&mut mine, pid, "maps", &maps);
        }
    }
    // A pid that exited and was reused while it was read must not lend the
    // new process's files (possibly another account's) to the old one.
    if identity(pid) == Some(before) {
        out.extend_from_slice(&mine);
    }
}

/// Linux only: elsewhere there is no `/proc` to read, and [`run`] refuses
/// before it gets here (the effective uid cannot be read).
#[cfg(not(target_os = "linux"))]
fn scan_one(_pid: u32, _uid: u32, _out: &mut Vec<u8>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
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
    }

    #[test]
    fn the_uid_comes_from_sudo_and_must_be_a_number() {
        assert_eq!(parse_uid(Some("1000")).unwrap(), 1000);
        assert!(parse_uid(None).is_err());
        assert!(parse_uid(Some("jimmy")).is_err());
    }

    #[test]
    fn status_uid_reads_the_requested_column() {
        let status = "Name:\tsh\nUid:\t1000\t0\t0\t0\nGid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(status_uid(status, 0), Some(1000));
        assert_eq!(status_uid(status, 1), Some(0));
        assert_eq!(status_uid("Name:\tsh\n", 0), None);
    }

    #[test]
    fn start_time_is_counted_from_the_last_parenthesis() {
        // A command name with spaces and a `)` must not shift the fields.
        let mut fields: Vec<String> = (3..=30).map(|n| n.to_string()).collect();
        fields[0] = "S".to_string();
        let stat = format!("42 (we ird) name) {}", fields.join(" "));
        assert_eq!(stat_start_time(&stat), Some(22));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_identity_is_readable() {
        let me = std::process::id();
        let (uid, start) = identity(me).expect("own /proc entry");
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        assert_eq!(Some(uid), status_uid(&status, 0));
        assert!(start > 0);
    }

    #[test]
    fn not_root_refuses_before_reading_anything() {
        if effective_uid() == Some(0) {
            return;
        }
        let err = run(&args(&["1"]), Some("1000")).unwrap_err();
        assert!(err.contains("must run as root"), "{err}");
    }
}
