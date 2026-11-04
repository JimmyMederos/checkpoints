//! Linux syscall counting and synchronized, process-specific kill injection.
//!
//! A plain counting run enumerates calls. Replay stops the chosen native
//! syscall ordinal, resumes other lineages, and kills only the selected
//! lineage after its complete thread group acknowledges SIGSTOP. Positions
//! are immediately *after* calls. Each traced command uses one allowed CPU;
//! replay uses its counting run's CPU. Fixture setup and the controller retain
//! their affinity. This exercises process death, not power-loss durability.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use checkpoint_format::{JsonObject, JsonValue, parse_json, stringify_json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillMode {
    Caller,
    Tree,
}

#[derive(Clone, Debug)]
pub struct Position {
    pub process: String,
    pub syscall: String,
    /// Per-syscall, per-tracee ordinal; read-only openat still increments it.
    pub ordinal: u64,
    /// Per-tracee mutation ordinal.
    pub mutation: u64,
    pub detail: String,
    pub fingerprint: String,
    pub pid: u64,
    pub cpu: u64,
    raw: JsonValue,
    baseline: Arc<Vec<JsonValue>>,
}

impl Position {
    pub fn key(&self) -> String {
        format!("{}/{}/{}", self.process, self.syscall, self.ordinal)
    }
}

#[derive(Debug)]
pub struct Trace {
    pub positions: Vec<Position>,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub elapsed_ms: u64,
    pub killed: Option<Position>,
}

fn field<'a>(value: &'a JsonValue, name: &str) -> Result<&'a JsonValue, String> {
    value
        .as_object()
        .and_then(|object| object.get(name))
        .ok_or_else(|| format!("missing controller field {name}"))
}

fn string(value: &JsonValue, name: &str) -> Result<String, String> {
    field(value, name)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("controller field {name} is not a string"))
}

fn number(value: &JsonValue, name: &str) -> Result<u64, String> {
    field(value, name)?
        .as_int()
        .and_then(|number| u64::try_from(number).ok())
        .ok_or_else(|| format!("controller field {name} is not a nonnegative integer"))
}

fn position(raw: &JsonValue, baseline: &Arc<Vec<JsonValue>>) -> Result<Position, String> {
    Ok(Position {
        process: string(raw, "process")?,
        syscall: string(raw, "syscall")?,
        ordinal: number(raw, "ordinal")?,
        mutation: number(raw, "mutation")?,
        detail: string(raw, "detail")?,
        fingerprint: string(raw, "fingerprint")?,
        pid: number(raw, "pid")?,
        cpu: number(raw, "cpu")?,
        raw: raw.clone(),
        baseline: Arc::clone(baseline),
    })
}

pub fn available() -> Result<(), String> {
    let python = Command::new("python3")
        .args(["-c", "import os,signal; assert hasattr(os,'pidfd_open'); assert hasattr(signal,'pidfd_send_signal')"])
        .output()
        .map_err(|error| format!("SKIPPED (python3/pidfd unavailable: {error})"))?;
    if !python.status.success() {
        return Err(format!(
            "SKIPPED (python3/pidfd unavailable: {})",
            String::from_utf8_lossy(&python.stderr)
        ));
    }
    let output = Command::new("strace")
        .args(["-e", "trace=none", "--", "true"])
        .output()
        .map_err(|error| format!("SKIPPED (strace unavailable: {error})"))?;
    if !output.status.success() {
        return Err(format!(
            "SKIPPED (strace/ptrace unavailable: {})",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

/// `artifacts` must be outside the target's world root. Each run gets its own
/// directory. The controller stores stdout, stderr, the full trace, and JSON.
pub fn run(
    command: Command,
    artifacts: &Path,
    world_root: &Path,
    target: Option<(&Position, KillMode)>,
) -> Result<Trace, String> {
    std::fs::create_dir_all(artifacts).map_err(|error| error.to_string())?;
    let mut controller = Command::new("python3");
    controller
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/kill-injection-driver.py"
        ))
        .arg("--artifacts")
        .arg(artifacts)
        .arg("--root")
        .arg(world_root);
    if let Some((target, mode)) = target {
        let mut request = target
            .raw
            .clone()
            .into_object()
            .ok_or("target position is not an object")?;
        request.set(
            "mode",
            JsonValue::from(match mode {
                KillMode::Caller => "caller",
                KillMode::Tree => "tree",
            }),
        );
        let prefix = target
            .baseline
            .iter()
            .filter(|raw| {
                string(raw, "process").is_ok_and(|process| process == target.process)
                    && number(raw, "mutation").is_ok_and(|mutation| mutation <= target.mutation)
            })
            .map(|raw| {
                let mut item = JsonObject::new();
                for key in ["syscall", "ordinal", "mutation", "fingerprint"] {
                    item.set(key, field(raw, key).expect("validated position").clone());
                }
                JsonValue::Object(item)
            })
            .collect();
        request.set("prefix", JsonValue::Array(prefix));
        let history = target
            .baseline
            .iter()
            .map(|raw| {
                let mut item = JsonObject::new();
                for key in ["process", "syscall", "ordinal", "mutation", "fingerprint"] {
                    item.set(key, field(raw, key).expect("validated position").clone());
                }
                JsonValue::Object(item)
            })
            .collect();
        request.set("history", JsonValue::Array(history));
        let path = artifacts.join("target.json");
        std::fs::write(
            &path,
            stringify_json(&JsonValue::Object(request)).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        controller.arg("--target").arg(path);
    }
    if let Some(directory) = command.get_current_dir() {
        controller.current_dir(directory);
    }
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            controller.env(key, value);
        } else {
            controller.env_remove(key);
        }
    }
    // Inherited developer settings must never arm product pause/crash seams.
    for key in [
        "CHECKPOINT_ALLOW_CRASH_POINTS",
        "CHECKPOINT_CRASH_AT",
        "CHECKPOINT_ALLOW_PAUSE_POINTS",
        "CHECKPOINT_PAUSE_AT",
        "CHECKPOINT_PAUSE_RELEASE",
        "CHECKPOINT_PAUSE_SIGNAL",
    ] {
        controller.env_remove(key);
    }
    let output = controller
        .arg("--")
        .arg(command.get_program())
        .args(command.get_args())
        .output()
        .map_err(|error| format!("start syscall controller: {error}"))?;
    let result = std::fs::read_to_string(artifacts.join("result.json")).map_err(|error| {
        format!(
            "read syscall result: {error}; controller stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })?;
    let result = parse_json(&result).map_err(|error| error.to_string())?;
    if let Ok(skip) = string(&result, "skip") {
        return Err(format!("SKIPPED ({skip})"));
    }
    if let Ok(error) = string(&result, "error") {
        let stdout = std::fs::read_to_string(artifacts.join("stdout")).unwrap_or_default();
        let stderr = std::fs::read_to_string(artifacts.join("stderr")).unwrap_or_default();
        return Err(format!(
            "syscall controller: {error}\nckpt stdout: {stdout}\nckpt stderr: {stderr}"
        ));
    }
    if !output.status.success() {
        return Err(format!(
            "syscall controller failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let baseline = Arc::new(
        field(&result, "positions")?
            .as_array()
            .ok_or("positions is not an array")?
            .to_vec(),
    );
    let positions = baseline
        .iter()
        .map(|raw| position(raw, &baseline))
        .collect::<Result<_, _>>()?;
    let killed = match field(&result, "killed")? {
        JsonValue::Null => None,
        raw => Some(position(raw, &baseline)?),
    };
    let code = field(&result, "code")?
        .as_int()
        .and_then(|code| i32::try_from(code).ok())
        .ok_or("invalid trace exit code")?;
    Ok(Trace {
        positions,
        code,
        stdout: string(&result, "stdout")?,
        stderr: string(&result, "stderr")?,
        elapsed_ms: number(&result, "elapsed_ms")?,
        killed,
    })
}

/// Multiset equality: duplicates, omissions, and unexpected hits all fail.
/// The caller passes precisely the scheduled positions (all in full mode).
pub fn exact_coverage(expected: &[Position], hit: &[Position]) -> Result<(), String> {
    let expected_set: BTreeSet<_> = expected.iter().map(Position::key).collect();
    let hit_set: BTreeSet<_> = hit.iter().map(Position::key).collect();
    if expected_set.len() != expected.len() || hit_set.len() != hit.len() {
        return Err("duplicate counted or killed syscall position".to_owned());
    }
    if expected_set != hit_set {
        return Err(format!(
            "killed/count coverage mismatch: missing={:?}, extra={:?}",
            expected_set.difference(&hit_set).collect::<Vec<_>>(),
            hit_set.difference(&expected_set).collect::<Vec<_>>()
        ));
    }
    Ok(())
}
