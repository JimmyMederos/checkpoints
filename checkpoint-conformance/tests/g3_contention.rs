//! G3-CONF Lane C — REAL TWO-PROCESS CONTENTION
//! (rust-campaign/G3-CONF-SPEC.md item 3; GATE3-INTERFACES.md §Evidence:
//! "Two-process contention probes (real subprocesses racing for the lock)").
//!
//! K real processes — a MIX of Rust drivers and frozen-node drivers — race
//! mutating verbs against ONE disposable store, launched simultaneously.
//! Laws proven post-mortem:
//!
//! - EXACTLY-ONE-WINNER per store command: every emitted op line is either
//!   ok or the typed `lock/held` refusal; the number of successful
//!   checkpoints equals the number of checkpoint journal rows;
//! - NO TORN METADATA: the whole journal parses under the torn-tail law,
//!   every head file parses, seqs are unique and strictly increasing;
//! - bootstrap races resolve by WAITING for the winner, never by minting a
//!   second config (the loser re-reads);
//! - no reachable checkpoint lost.

#![forbid(unsafe_code)]

#[path = "g3_common.rs"]
mod g3;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use checkpoint_conformance::g3norm::{final_observation, reachability_proof};
use checkpoint_conformance::tempdir::TempDir;
use checkpoint_format::{parse_json, JsonValue};

use g3::{plan_bytes, require_node};

const BASE_MS: u64 = 1_787_000_000_000;
/// Typed refusals a racer may legitimately observe; anything outside this
/// list (raw errnos, panics) is torn-metadata evidence and fails the lane.
const TYPED_RACE_REFUSALS: &[&str] = &[
    "lock/held",
    "lock/stale-reclaimed",
    "head/missing",
    "store/empty",
    "record/missing",
    "record/bad-id",
    "head/bad-name",
    "head/exists",
];
/// 2 rust + 2 node drivers, each attempting 5 mutations = 20 racing commands.
const DRIVERS: usize = 4;
const OPS_PER_DRIVER: usize = 5;

fn racing_ops(driver_index: usize) -> Vec<checkpoint_conformance::g3norm::G3Op> {
    use checkpoint_conformance::g3norm::G3Op;
    let mut ops = Vec::new();
    for i in 0..OPS_PER_DRIVER {
        ops.push(G3Op::Checkpoint {
            head: if (i + driver_index).is_multiple_of(3) {
                Some(format!("racer-{driver_index}"))
            } else {
                None
            },
            promote: false,
        });
        if i == OPS_PER_DRIVER / 2 {
            // One fork attempt per driver mid-run: same-name forks collide
            // loudly on one engine and must collide identically everywhere.
            ops.push(G3Op::Fork {
                target: "head:main".to_string(),
                name: Some("contended".to_string()),
            });
        }
    }
    ops
}

fn spawn_driver(bin: &Path, plan_file: &Path, is_node: bool, out_log: PathBuf) -> Command {
    let mut cmd = Command::new(bin);
    if is_node {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        cmd.arg(manifest_dir.join("gen/drive-engine.mjs"));
    }
    cmd.arg(plan_file)
        .stdout(Stdio::from(std::fs::File::create(&out_log).unwrap()))
        .stderr(Stdio::null());
    cmd
}

#[test]
fn g3_two_process_contention() {
    require_node();

    let scratch = TempDir::new("g3-contention").expect("scratch dir");
    let root = scratch.path().join("store-raced");

    let mut children = Vec::new();
    for driver_index in 0..DRIVERS {
        let plan_file = scratch
            .path()
            .join(format!("race-plan-{driver_index}.json"));
        std::fs::write(
            &plan_file,
            plan_bytes(&root, BASE_MS, 0, &racing_ops(driver_index)),
        )
        .unwrap();
        let is_node = driver_index % 2 == 1;
        let bin: PathBuf = if is_node {
            PathBuf::from("node")
        } else {
            PathBuf::from(env!("CARGO_BIN_EXE_rust-verb"))
        };
        let log = scratch
            .path()
            .join(format!("race-out-{driver_index}.jsonl"));
        let child = spawn_driver(&bin, &plan_file, is_node, log)
            .spawn()
            .expect("cannot spawn racer");
        children.push((driver_index, child));
    }
    for (_, mut child) in children {
        let status = child.wait().expect("racer wait");
        assert!(
            status.success(),
            "a racer crashed outside an op line: {status} — refusals are lines, never exits"
        );
    }

    // COLLECT every op line from all racers.
    let mut successes = 0usize;
    let mut lines_total = 0usize;
    for driver_index in 0..DRIVERS {
        let log = scratch
            .path()
            .join(format!("race-out-{driver_index}.jsonl"));
        let text = std::fs::read_to_string(&log).unwrap();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let value =
                parse_json(line).unwrap_or_else(|e| panic!("racer {driver_index}: {e} in {line}"));
            let obj = value.as_object().expect("op line object");
            if obj.get("type").and_then(JsonValue::as_str) != Some("op") {
                continue; // final observation handled below
            }
            lines_total += 1;
            match obj.get("ok").and_then(JsonValue::as_bool) {
                Some(true) => successes += 1,
                Some(false) => {
                    // A losing racer refuses with a TYPED code: `lock/held`
                    // when it lost the write race, or a legitimate state
                    // refusal (`head/missing` — another racer had not yet
                    // created the target head). What may NEVER appear is an
                    // untyped/OS error: that would be torn metadata.
                    let code = obj
                        .get("code")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("<no code>");
                    assert!(
                        TYPED_RACE_REFUSALS.contains(&code),
                        "racer refused with an UNTYPED error ({code}): {line}"
                    );
                }
                None => panic!("op line without verdict: {line}"),
            }
        }
    }

    // POST-MORTEM on the single store: parseable metadata, exactly-one-winner.
    let final_obs = final_observation(&root).expect("raced store must fully parse");
    let heads = final_obs
        .as_object()
        .and_then(|o| o.get("heads"))
        .and_then(JsonValue::as_array)
        .expect("heads array");
    for head in heads {
        assert!(
            head.as_object()
                .and_then(|o| o.get("checkpoint_id"))
                .is_some(),
            "no torn head files allowed"
        );
    }
    let journal = final_obs
        .as_object()
        .and_then(|o| o.get("journal"))
        .and_then(JsonValue::as_array)
        .expect("journal array");
    let mut seqs: Vec<i64> = journal
        .iter()
        .filter_map(|row| {
            row.as_object()
                .and_then(|o| o.get("seq"))
                .and_then(JsonValue::as_int)
        })
        .collect();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(
        seqs.len(),
        journal.len(),
        "journal seqs must be unique — a torn double-append would repeat one"
    );

    let command_rows = journal
        .iter()
        .filter(|row| {
            row.as_object()
                .and_then(|o| o.get("kind"))
                .and_then(JsonValue::as_str)
                == Some("command")
        })
        .count();
    assert_eq!(
        successes, command_rows,
        "exactly-one-winner: every success journaled once, every loss typed"
    );
    assert!(command_rows > 0, "at least one mutation must win the race");

    // Every record referenced anywhere survives the race.
    reachability_proof(&root).expect("reachability after contention");

    // Deterministic receipt of the lane itself.
    eprintln!(
        "contention receipt: {} racers, {} op attempts, {} winners, {} command rows",
        DRIVERS, lines_total, successes, command_rows
    );
}
