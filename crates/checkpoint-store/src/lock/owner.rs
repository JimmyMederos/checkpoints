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
    /// This holder's boot UUID on Linux and macOS.
    pub(super) boot_id: Option<String>,
    /// Application-specific digest of the stable OS machine identity.
    pub(super) machine_id: Option<String>,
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
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        checkpoint_fs::process::host_node_name().ok_or_else(unavailable)
    }
    #[cfg(not(any(unix, windows)))]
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
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // `kill(pid, 0)`: only ESRCH proves absence. No start time is
        // reported, so a live pid is always taken to be the owner (a reused
        // pid keeps the lock held until it exits: refuse, never steal).
        match checkpoint_fs::process::pid_probe(pid) {
            checkpoint_fs::process::PidProbe::Absent => Probe::Absent,
            checkpoint_fs::process::PidProbe::Present => Probe::Present(None),
            checkpoint_fs::process::PidProbe::Unknown => Probe::Unknown,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        Probe::Unknown
    }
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

/// This boot's ID on platforms that report one.
fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        Procfs::real().boot_id()
    }
    #[cfg(target_os = "macos")]
    {
        // Cache the kernel's boot-session UUID so lock contention cannot
        // turn into repeated sysctl subprocesses.
        static BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        BOOT.get_or_init(|| {
            let output = std::process::Command::new("/usr/sbin/sysctl")
                .args(["-n", "kern.bootsessionuuid"])
                .env_clear()
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            normalize_uuid(std::str::from_utf8(&output.stdout).ok()?.trim())
        })
        .clone()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    None
}

fn normalize_uuid(id: &str) -> Option<String> {
    (id.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && id
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_hexdigit())
        && id.bytes().any(|byte| byte != b'0' && byte != b'-'))
    .then(|| id.to_ascii_lowercase())
}

#[cfg(target_os = "linux")]
fn read_machine_id() -> Option<String> {
    use std::io::Read;
    ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .iter()
        .find_map(|path| {
            let mut text = String::new();
            std::fs::File::open(path)
                .ok()?
                .take(128)
                .read_to_string(&mut text)
                .ok()?;
            let id = text.trim();
            (text.len() < 128
                && id.len() == 32
                && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                && id.bytes().any(|byte| byte != b'0'))
            .then(|| id.to_ascii_lowercase())
        })
}

#[cfg(target_os = "macos")]
fn read_machine_id() -> Option<String> {
    let output = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .env_clear()
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    text.lines().find_map(|line| {
        let (_, value) = line.split_once("\"IOPlatformUUID\" = ")?;
        normalize_uuid(value.strip_prefix('"')?.strip_suffix('"')?)
    })
}

#[cfg(windows)]
fn read_machine_id() -> Option<String> {
    checkpoint_fs::windows_machine_guid()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn read_machine_id() -> Option<String> {
    None
}

fn machine_id() -> Option<&'static str> {
    static MACHINE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    MACHINE
        .get_or_init(|| {
            let mut hash = checkpoint_format::Sha256::new();
            hash.update(b"ckpt-store-lock:");
            hash.update(std::env::consts::OS);
            hash.update(b":");
            hash.update(read_machine_id()?);
            Some(checkpoint_cas::pack::hex_from_raw(&hash.finalize()))
        })
        .as_deref()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(PartialEq, Eq)]
enum OwnerBoot {
    Current,
    Previous,
    Unverified,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn owner_boot(owner: &OwnerStamp, machine: Option<&str>, boot: Option<&str>) -> OwnerBoot {
    let (Some(theirs), Some(ours)) = (owner.boot_id.as_deref(), boot) else {
        return OwnerBoot::Unverified;
    };
    match owner.machine_id.as_deref() {
        Some(id) if Some(id) != machine => OwnerBoot::Unverified,
        _ if theirs == ours => OwnerBoot::Current,
        Some(_) => OwnerBoot::Previous,
        // A legacy stamp's different boot may belong to a live machine
        // with the same hostname. Only a matching boot proves locality.
        None => OwnerBoot::Unverified,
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
    if let Some(machine) = machine_id() {
        object.set("machine_id", JsonValue::from(machine));
    }
    canonical_bytes(&JsonValue::Object(object))
}

/// Probe only a holder whose boot and namespace are local. A previous
/// boot proves death when the stamp identifies this same machine.
#[cfg(target_os = "linux")]
pub(super) fn owner_provably_dead(owner: &OwnerStamp) -> bool {
    owner_provably_dead_in(&Procfs::real(), owner, machine_id())
}

#[cfg(target_os = "linux")]
pub(super) fn owner_provably_dead_in(
    proc: &Procfs,
    owner: &OwnerStamp,
    machine: Option<&str>,
) -> bool {
    let Some(pid) = owner.pid.filter(|pid| *pid > 0) else {
        return false;
    };
    match owner_boot(owner, machine, proc.boot_id().as_deref()) {
        OwnerBoot::Previous => return true,
        OwnerBoot::Unverified => return false,
        OwnerBoot::Current => {}
    }
    if !matches!((&owner.pid_ns, proc.namespace()), (Some(theirs), Some(ours)) if *theirs == ours) {
        return false;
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
    let Some(pid) = owner.pid.filter(|pid| *pid > 0) else {
        return false;
    };
    #[cfg(target_os = "macos")]
    match owner_boot(owner, machine_id(), boot_id().as_deref()) {
        OwnerBoot::Previous => return true,
        OwnerBoot::Unverified => return false,
        OwnerBoot::Current => {}
    }
    #[cfg(not(target_os = "macos"))]
    if !matches!((owner.machine_id.as_deref(), machine_id()), (Some(theirs), Some(ours)) if theirs == ours)
    {
        return false;
    }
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
        machine_id: None,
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
        .and_then(normalize_uuid);
    owner.machine_id = object
        .get("machine_id")
        .map(|value| value.as_str().unwrap_or_default().to_string());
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
