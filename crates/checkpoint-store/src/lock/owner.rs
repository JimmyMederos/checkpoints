//! Lock stamp encoding and fail-closed platform owner-liveness proofs.

use checkpoint_format::error::refusal;
use checkpoint_format::{canonical_bytes, parse_json, CheckpointError, JsonObject, JsonValue};
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

/// What one acquire wrote: the ownership identity compared at release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockStamp {
    pub pid: i64,
    pub host: String,
    pub command: String,
    pub started_at: String,
}

impl LockStamp {
    pub(super) fn canonical_bytes(&self) -> Result<Vec<u8>, CheckpointError> {
        canonical_bytes(&JsonValue::Object(JsonObject::from([
            ("command", JsonValue::from(self.command.as_str())),
            ("host", JsonValue::from(self.host.as_str())),
            ("pid", JsonValue::Int(self.pid)),
            ("started_at", JsonValue::from(self.started_at.as_str())),
        ])))
    }
}

/// Another holder's stamp as READ from disk. Any parse failure collapses to
/// `unreadable: true` — an unparseable lock is a LOCK, never "no lock here"
#[derive(Debug, Clone)]
pub(super) struct OwnerStamp {
    pub(super) pid: Option<i64>,
    pub(super) host: Option<String>,
    pub(super) started_at: Option<String>,
    /// The holder's process start time as the OS counts it, when it
    /// recorded one: a live pid with a DIFFERENT start time is a reused pid.
    pub(super) pid_start: Option<String>,
    /// The holder's pid namespace, when it recorded one (Linux): a pid from
    /// another namespace cannot be looked up here.
    pub(super) pid_ns: Option<String>,
    /// The boot the holder ran in (Linux `boot_id`): a stamp from another
    /// boot on this host is a dead holder, every process of that boot being
    /// gone.
    pub(super) boot_id: Option<String>,
    pub(super) unreadable: bool,
}

/// This host's identity (module doc §platform divergences).
pub(super) fn host_name() -> Result<String, CheckpointError> {
    fn unavailable() -> CheckpointError {
        refusal(
            "lock/host-unavailable",
            "this platform cannot report a trustworthy hostname; refusing to guess a \
             lock-owner identity",
            JsonObject::from([(
                "recover",
                JsonValue::from("supply the host explicitly via the lock options"),
            )]),
        )
    }
    #[cfg(target_os = "linux")]
    {
        let read = |path: &str| -> Option<String> {
            std::fs::read_to_string(path)
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
        };
        read("/proc/sys/kernel/hostname")
            .or_else(|| read("/etc/hostname"))
            .ok_or_else(unavailable)
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .filter(|name| !name.is_empty())
            .ok_or_else(unavailable)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Err(unavailable())
    }
}

/// What the OS says about a pid on this host.
enum Probe {
    /// No such process.
    Absent,
    /// A process, with its start time when the platform reports one.
    Present(Option<String>),
    /// The probe failed; callers conservatively treat it as alive.
    Unknown,
}

fn probe_process(pid: i64) -> Probe {
    if pid <= 0 {
        return Probe::Absent;
    }
    #[cfg(target_os = "linux")]
    {
        Procfs::real().probe(pid)
    }
    #[cfg(windows)]
    {
        // OpenProcess + GetProcessTimes through the fs crate's scoped-unsafe
        // Windows module: no child process, no PATH, no execution policy,
        // no locale. A pid that does not fit a u32 cannot be a Windows pid.
        let Ok(pid) = u32::try_from(pid) else {
            return Probe::Absent;
        };
        match checkpoint_fs::windows_process_probe(pid) {
            checkpoint_fs::ProcessProbe::Absent => Probe::Absent,
            checkpoint_fs::ProcessProbe::Present(start) => Probe::Present(start),
            checkpoint_fs::ProcessProbe::Unknown => Probe::Unknown,
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        // `ps -o lstart=` prints the start time to the SECOND, so a pid
        // reused within the same second as its former holder's start is not
        // told apart (a one-second blind spot, far narrower than none), and
        // its format follows the locale unless forced: LC_ALL=C pins it. Any
        // output that is not that shape is an unknown start time ("alive,
        // never stale"), never a mismatch.
        match std::process::Command::new("ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .output()
        {
            Err(_) => Probe::Unknown,
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if output.status.success() && !text.is_empty() {
                    Probe::Present(valid_lstart(&text).then_some(text))
                } else if output.status.code() == Some(1) {
                    Probe::Absent
                } else {
                    Probe::Unknown
                }
            }
        }
    }
}

/// Is `text` a C-locale `ps -o lstart=` value, `Www Mmm dd hh:mm:ss yyyy`?
/// Anything else (a localised or reformatted line) is not trusted as a start
/// time. Used by the non-Linux unix probe; checked on every platform.
#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
pub(super) fn valid_lstart(text: &str) -> bool {
    let fields: Vec<&str> = text.split_whitespace().collect();
    let [weekday, month, day, clock, year] = fields[..] else {
        return false;
    };
    let alpha3 = |s: &str| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic());
    let digits = |s: &str, n: std::ops::RangeInclusive<usize>| {
        n.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
    };
    let clock_ok = clock.split(':').count() == 3 && clock.split(':').all(|p| digits(p, 2..=2));
    alpha3(weekday) && alpha3(month) && digits(day, 1..=2) && clock_ok && digits(year, 4..=4)
}

/// This process's PID namespace, where the platform has them.
fn pid_namespace() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        Procfs::real().namespace()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// This boot's id (Linux), or `None`.
fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        Procfs::real().boot_id()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The Linux `/proc` as a value, so that every judgement made from it can be
/// tested against a fake root (the root is injected, never a verdict).
#[cfg(target_os = "linux")]
pub(super) struct Procfs {
    pub(super) root: PathBuf,
}

#[cfg(target_os = "linux")]
impl Procfs {
    fn real() -> Procfs {
        Procfs {
            root: PathBuf::from("/proc"),
        }
    }

    fn read(&self, rel: &[&str]) -> Option<String> {
        let path = rel
            .iter()
            .fold(self.root.clone(), |path, part| path.join(part));
        std::fs::read_to_string(path).ok()
    }

    /// Can this process read its OWN entry? If not, `/proc` is missing or is
    /// not this process's view (a chroot or sandbox without it), and "no such
    /// pid" means nothing.
    fn sees_itself(&self) -> bool {
        self.read(&["self", "stat"]).is_some()
    }

    /// Is `/proc` mounted with `hidepid`? Then another user's live process
    /// looks absent. `None`: cannot tell (no mount line to read).
    fn hides_other_processes(&self) -> Option<bool> {
        let mountinfo = self.read(&["self", "mountinfo"])?;
        let mut hidden = None;
        for line in mountinfo.lines() {
            let Some((before, after)) = line.split_once(" - ") else {
                continue;
            };
            let before: Vec<&str> = before.split_whitespace().collect();
            let after: Vec<&str> = after.split_whitespace().collect();
            if before.get(4) != Some(&"/proc") || after.first() != Some(&"proc") {
                continue;
            }
            let options = format!(
                "{},{}",
                before.get(5).copied().unwrap_or(""),
                after.get(2).copied().unwrap_or("")
            );
            hidden = Some(options.split(',').any(|option| {
                option
                    .strip_prefix("hidepid=")
                    .is_some_and(|value| !matches!(value, "0" | "off"))
            }));
        }
        hidden
    }

    fn namespace(&self) -> Option<String> {
        std::fs::read_link(self.root.join("self").join("ns").join("pid"))
            .ok()
            .map(|link| link.to_string_lossy().into_owned())
    }

    /// Is this process in the host's initial PID namespace? `NSpid` in
    /// `/proc/self/status` lists one pid per namespace level; one entry means
    /// there is no outer namespace. `None`: not stated (old kernel).
    fn in_initial_namespace(&self) -> Option<bool> {
        let status = self.read(&["self", "status"])?;
        let line = status.lines().find(|l| l.starts_with("NSpid:"))?;
        Some(line.split_whitespace().skip(1).count() == 1)
    }

    fn boot_id(&self) -> Option<String> {
        self.read(&["sys", "kernel", "random", "boot_id"])
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    /// `Absent` needs positive proof: our own entry is readable, `/proc` is
    /// not hiding other users' processes, and this pid's entry is missing.
    /// Anything else that goes wrong is `Unknown`.
    fn probe(&self, pid: i64) -> Probe {
        match std::fs::read_to_string(self.root.join(pid.to_string()).join("stat")) {
            // Field 22 (starttime, clock ticks since boot). The command name
            // is field 2 and may hold spaces and parentheses, so count from
            // the LAST ')': fields 3.. follow it.
            Ok(text) => Probe::Present(
                text.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(19))
                    .map(str::to_string),
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.sees_itself() && self.hides_other_processes() == Some(false) {
                    Probe::Absent
                } else {
                    Probe::Unknown
                }
            }
            Err(_) => Probe::Unknown,
        }
    }
}

/// The stamp as written: the four canonical fields plus, when this platform
/// can state them, the process start time and PID namespace that make the
/// pid unambiguous.
pub(super) fn stamp_payload(stamp: &LockStamp) -> Result<Vec<u8>, CheckpointError> {
    let mut object = JsonObject::from([
        ("command", JsonValue::from(stamp.command.as_str())),
        ("host", JsonValue::from(stamp.host.as_str())),
        ("pid", JsonValue::Int(stamp.pid)),
        ("started_at", JsonValue::from(stamp.started_at.as_str())),
    ]);
    if let Probe::Present(Some(start)) = probe_process(stamp.pid) {
        object.set("pid_start", JsonValue::from(start));
    }
    if let Some(namespace) = pid_namespace() {
        object.set("pid_ns", JsonValue::from(namespace));
    }
    if let Some(boot) = boot_id() {
        object.set("boot_id", JsonValue::from(boot));
    }
    canonical_bytes(&JsonValue::Object(object))
}

/// Is the same-host `owner` PROVABLY dead? Only then may its lock be taken
/// over; "dead" needs positive proof and every doubt answers `false` (never
/// steal a maybe-live lock). On Linux it is proven by either of:
/// - a different BOOT: the stamp's `boot_id` differs from this boot's, so
///   every process of the stamp's boot is gone (the one case where "different"
///   proves death; the caller has already matched the host);
/// - the pid's `/proc` entry missing, where that means something: our own
///   entry is readable, `/proc` hides nothing (`hidepid`), this process's PID
///   namespace is known and the stamp's is the same (or the stamp predates
///   namespaces and we are in the host's initial namespace), so the stamp's
///   pid is a pid of THIS `/proc`; or a live pid whose start time differs from
///   the recorded one (a reused pid).
///
/// A pid from another namespace, a missing or hidden `/proc`, an unknown
/// namespace, or a failed probe is alive. With no start time recorded (older
/// stamps) a live pid is taken to be the owner.
#[cfg(target_os = "linux")]
pub(super) fn owner_provably_dead(owner: &OwnerStamp) -> bool {
    owner_provably_dead_in(&Procfs::real(), owner)
}

#[cfg(target_os = "linux")]
pub(super) fn owner_provably_dead_in(proc: &Procfs, owner: &OwnerStamp) -> bool {
    let Some(pid) = owner.pid else {
        return true;
    };
    if let (Some(theirs), Some(ours)) = (&owner.boot_id, proc.boot_id()) {
        if *theirs != ours {
            return true;
        }
    }
    match (&owner.pid_ns, proc.namespace()) {
        (Some(theirs), Some(ours)) if *theirs == ours => {}
        // Another namespace, or ours unknown: this /proc cannot speak for it.
        (Some(_), _) => return false,
        // A stamp from before namespaces were recorded: only the host's own
        // (initial) namespace can be assumed to be where it was written.
        (None, _) => {
            if proc.in_initial_namespace() != Some(true) {
                return false;
            }
        }
    }
    match proc.probe(pid) {
        Probe::Absent => true,
        Probe::Unknown => false,
        Probe::Present(now) => match (&owner.pid_start, now) {
            (Some(recorded), Some(now)) => *recorded != now,
            _ => false,
        },
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn owner_provably_dead(owner: &OwnerStamp) -> bool {
    let Some(pid) = owner.pid else {
        return true;
    };
    match probe_process(pid) {
        Probe::Absent => true,
        Probe::Unknown => false,
        Probe::Present(now) => match (&owner.pid_start, now) {
            (Some(recorded), Some(now)) => *recorded != now,
            _ => false,
        },
    }
}

/// Parse a stored stamp leniently; ANY failure is the unreadable owner
pub(super) fn parse_stamp(bytes: &[u8]) -> OwnerStamp {
    let mut owner = OwnerStamp {
        pid: None,
        host: None,
        started_at: None,
        pid_start: None,
        pid_ns: None,
        boot_id: None,
        unreadable: true,
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return owner;
    };
    let Ok(parsed) = parse_json(text) else {
        return owner;
    };
    let Some(object) = parsed.as_object() else {
        return owner;
    };
    owner.pid = object.get("pid").and_then(JsonValue::as_int);
    owner.host = object
        .get("host")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.started_at = object
        .get("started_at")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.pid_start = object
        .get("pid_start")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.pid_ns = object
        .get("pid_ns")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.boot_id = object
        .get("boot_id")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    owner.unreadable = false;
    owner
}

/// The owner row as notice/refusal detail (`detail.owner`).
pub(super) fn stamp_value(owner: &OwnerStamp) -> JsonValue {
    if owner.unreadable {
        return JsonValue::Object(JsonObject::from([("unreadable", JsonValue::Bool(true))]));
    }
    JsonValue::Object(JsonObject::from([
        (
            "pid",
            owner.pid.map(JsonValue::Int).unwrap_or(JsonValue::Null),
        ),
        (
            "host",
            owner
                .host
                .as_deref()
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null),
        ),
        (
            "started_at",
            owner
                .started_at
                .as_deref()
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null),
        ),
    ]))
}
