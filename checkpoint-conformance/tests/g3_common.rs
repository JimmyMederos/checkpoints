//! Shared G3-CONF harness: deterministic PRNG + op generator, driver
//! invocation (node + rust-verb), plan serialization, stream comparison.
//! Laws live in rust-campaign/G3-CONF-SPEC.md; this module adds no policy.

#![forbid(unsafe_code)]
// Each test binary embeds this module; not every lane uses every helper.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_conformance::g3norm::first_mismatch as streams_first_mismatch;
use checkpoint_format::{parse_json, stringify_json, JsonObject, JsonValue};

/// xorshift64* — committed, dependency-free, OS-entropy-free determinism.
#[allow(dead_code)]
pub struct Rng(u64);

#[allow(dead_code)]
impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// The committed seed list (SPEC §Determinism laws). Extending it is an
/// evidence-bearing act: new seeds run everywhere the lane runs.
#[allow(dead_code)]
pub const SEEDS: &[u64] = &[0xC0FFEE01, 0xDEADBEEF, 123456789, 0x5EED5EED, 777, 20260824];
#[allow(dead_code)]
pub const OPS_PER_SEED: usize = 32;

/// Deterministic random operation sequence over the fixed head-name pool.
/// Deliberately reaches refusal paths too (unknown ids, missing heads,
/// delete-current guards): a matching typed refusal on BOTH engines is
/// exactly the contract evidence the lane exists to collect.
#[allow(dead_code)]
pub fn generate_ops(seed: u64, count: usize) -> Vec<checkpoint_conformance::g3norm::G3Op> {
    use checkpoint_conformance::g3norm::G3Op;
    let mut rng = Rng::new(seed);
    let pool = ["main", "exp", "lab", "side"];
    let bogus_id = "f".repeat(64);
    let mut ops = Vec::with_capacity(count);
    for _ in 0..count {
        let pick = rng.below(100);
        let r = (rng.below(pool.len() as u64)) as usize;
        let op = if pick < 38 {
            G3Op::Checkpoint {
                head: if rng.below(2) == 0 {
                    None
                } else {
                    Some(pool[r].to_string())
                },
                promote: rng.below(4) == 0,
            }
        } else if pick < 53 {
            let target = if rng.below(5) == 0 {
                format!("id:{bogus_id}")
            } else {
                format!("head:{}", pool[r])
            };
            G3Op::Fork {
                target,
                name: if rng.below(2) == 0 {
                    Some(format!("fork-{}", rng.below(1000)))
                } else {
                    None
                },
            }
        } else if pick < 63 {
            G3Op::DeleteHead {
                name: pool[r].to_string(),
            }
        } else if pick < 73 {
            let other = pool[(r + 1) % pool.len()];
            G3Op::Overwrite {
                name: pool[r].to_string(),
                target: format!("head:{other}"),
            }
        } else if pick < 88 {
            G3Op::Undo
        } else {
            G3Op::Redo
        };
        ops.push(op);
    }
    ops
}

fn ops_to_json(ops: &[checkpoint_conformance::g3norm::G3Op]) -> JsonValue {
    use checkpoint_conformance::g3norm::G3Op;
    let rows = ops
        .iter()
        .map(|op| {
            let mut o = JsonObject::new();
            match op {
                G3Op::Checkpoint { head, promote } => {
                    o.set("op", JsonValue::from("checkpoint"));
                    if let Some(head) = head {
                        o.set("head", JsonValue::from(head.as_str()));
                    }
                    o.set("promote", JsonValue::Bool(*promote));
                }
                G3Op::Fork { target, name } => {
                    o.set("op", JsonValue::from("fork"));
                    o.set("target", JsonValue::from(target.as_str()));
                    if let Some(name) = name {
                        o.set("name", JsonValue::from(name.as_str()));
                    }
                }
                G3Op::DeleteHead { name } => {
                    o.set("op", JsonValue::from("delete_head"));
                    o.set("name", JsonValue::from(name.as_str()));
                }
                G3Op::Overwrite { name, target } => {
                    o.set("op", JsonValue::from("overwrite"));
                    o.set("name", JsonValue::from(name.as_str()));
                    o.set("target", JsonValue::from(target.as_str()));
                }
                G3Op::Undo => {
                    o.set("op", JsonValue::from("undo"));
                }
                G3Op::Redo => {
                    o.set("op", JsonValue::from("redo"));
                }
            }
            JsonValue::Object(o)
        })
        .collect();
    JsonValue::Array(rows)
}

/// Serialize a plan (root, base clock, op slice starting at global index
/// `first`) to bytes — the tick law (`base + executed*1000`) is preserved by
/// passing `first` so per-segment clocks align across engines.
pub fn plan_bytes(
    root: &Path,
    base_ms: u64,
    first_op_index: usize,
    ops: &[checkpoint_conformance::g3norm::G3Op],
) -> Vec<u8> {
    plan_bytes_with(root, base_ms, first_op_index, ops, None)
}

/// [`plan_bytes`] with a contention barrier path (SPEC §Plan schema).
#[allow(clippy::too_many_arguments)]
pub fn plan_bytes_with(
    root: &Path,
    base_ms: u64,
    first_op_index: usize,
    ops: &[checkpoint_conformance::g3norm::G3Op],
    barrier: Option<&Path>,
) -> Vec<u8> {
    plan_bytes_ready(root, base_ms, first_op_index, ops, barrier, None)
}

/// [`plan_bytes`] with barrier AND readiness-marker paths (contention).
#[allow(clippy::too_many_arguments)]
pub fn plan_bytes_ready(
    root: &Path,
    base_ms: u64,
    first_op_index: usize,
    ops: &[checkpoint_conformance::g3norm::G3Op],
    barrier: Option<&Path>,
    ready: Option<&Path>,
) -> Vec<u8> {
    let mut plan = JsonObject::new();
    plan.set("root", JsonValue::from(root.to_string_lossy().as_ref()));
    plan.set("project_id", JsonValue::from("proj"));
    plan.set("root_id", JsonValue::from("root"));
    plan.set(
        "now_epoch_ms",
        JsonValue::Int((base_ms + (first_op_index as u64) * 1000) as i64),
    );
    if let Some(barrier) = barrier {
        plan.set(
            "barrier",
            JsonValue::from(barrier.to_string_lossy().as_ref()),
        );
    }
    if let Some(ready) = ready {
        plan.set("ready", JsonValue::from(ready.to_string_lossy().as_ref()));
    }
    plan.set("ops", ops_to_json(ops));
    stringify_json(&JsonValue::Object(plan))
        .unwrap()
        .into_bytes()
}

/// Node is HARD-required wherever a JS leg runs: an unavailable oracle is a
/// failure, never a skip (hard law).
pub fn require_node() {
    match Command::new("node").arg("--version").output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => panic!(
            "`node --version` exited with {}; the JS leg FAILED, never skipped",
            output.status
        ),
        Err(err) => panic!("`node` not runnable ({err}); the JS leg FAILED, never skipped"),
    }
}

fn parse_lines(stdout: &str, who: &str) -> Vec<JsonValue> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
        .map(|(i, line)| {
            parse_json(line)
                .unwrap_or_else(|err| panic!("{who}: unparseable output line {i}: {err}"))
        })
        .collect()
}

/// Run the frozen-engine node driver against a plan file.
pub fn run_node_driver(plan_file: &Path) -> Vec<JsonValue> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new("node")
        .arg(manifest_dir.join("gen/drive-engine.mjs"))
        .arg(plan_file)
        .output()
        .expect("cannot spawn node");
    assert!(
        output.status.success(),
        "drive-engine exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    parse_lines(&String::from_utf8_lossy(&output.stdout), "drive-engine")
}

/// Run the Rust verb driver against a plan file.
pub fn run_rust_driver(plan_file: &Path) -> Vec<JsonValue> {
    let bin = env!("CARGO_BIN_EXE_rust-verb");
    let output = Command::new(bin)
        .arg(plan_file)
        .output()
        .expect("cannot spawn rust-verb");
    assert!(
        output.status.success(),
        "rust-verb exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    parse_lines(&String::from_utf8_lossy(&output.stdout), "rust-verb")
}

/// Structural comparison of two normalized streams; panics naming the FIRST
/// differing line and path (object key order ignored).
pub fn assert_streams_equal(js: &[JsonValue], rust: &[JsonValue]) {
    assert_eq!(
        js.len(),
        rust.len(),
        "stream length differs: js={} rust={}",
        js.len(),
        rust.len()
    );
    for (i, (a, b)) in js.iter().zip(rust.iter()).enumerate() {
        if let Some(path) = streams_first_mismatch(a, b) {
            panic!(
                "engines diverge at line {i} ({path}):\n  js:   {}\n  rust: {}",
                stringify_json(a).unwrap_or_default(),
                stringify_json(b).unwrap_or_default()
            );
        }
    }
}
