//! G3-CONF Lane C — REAL TWO-PROCESS CONTENTION
//! (rust-campaign/G3-CONF-SPEC.md item 3; GATE3-INTERFACES.md §Evidence:
//! "Two-process contention probes (real subprocesses racing for the lock)").
//!
//! TWO proofs, both over real concurrent processes:
//!
//! PART 1 — SYNCHRONIZED ROUNDS, EXACTLY ONE WINNER (exit-review P1
//! correction: the first version had no per-operation barrier, so a fully
//! serialized run passed). Each round:
//!   1. the harness WITNESSES the pre-state (the round head is absent);
//!   2. four racers (2 rust + 2 frozen-node) are spawned and hold at a
//!      barrier file that does not exist yet;
//!   3. the harness releases them; all attempt the SAME mutation against
//!      that witnessed state;
//!   4. the harness asserts EXACTLY ONE success per round, every loser on a
//!      typed refusal (`lock/held` or `head/exists`), exactly ONE new
//!      journal command row, and one head at the winning record.
//!
//! PART 2 — FREE-FOR-ALL RACE: mixed engines race 24 independent mutations
//! without synchronization; post-mortem laws: successes == command rows,
//! seqs unique, every head file parses, no torn metadata, reachability of
//! every parent chain intact.

#![forbid(unsafe_code)]

#[path = "g3_common.rs"]
mod g3;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use checkpoint_conformance::g3norm::{final_observation, reachability_proof};
use checkpoint_conformance::tempdir::TempDir;
use checkpoint_format::{parse_json, JsonObject, JsonValue};
use checkpoint_history::heads::{CurrentHead, HeadStoreReader};
use checkpoint_history::journal::JournalReader;

use checkpoint_conformance::g3norm::G3Op;
use g3::{plan_bytes, plan_bytes_with, require_node};

const BASE_MS: u64 = 1_787_000_000_000;
/// Part 1: rounds × racers all attempting the SAME mutation.
const ROUNDS: usize = 6;
const RACERS: usize = 4;
/// Part 2: unsynchronized mixed race shape.
const FREE_DRIVERS: usize = 4;
const FREE_OPS_PER_DRIVER: usize = 6;

fn racer_bin(is_node: bool) -> (PathBuf, bool) {
    if is_node {
        (PathBuf::from("node"), true)
    } else {
        (PathBuf::from(env!("CARGO_BIN_EXE_rust-verb")), false)
    }
}

fn spawn(plan_file: &Path, is_node: bool, log: &Path) -> Child {
    let (bin, node) = racer_bin(is_node);
    let mut cmd = Command::new(bin);
    if node {
        cmd.arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gen/drive-engine.mjs"));
    }
    cmd.arg(plan_file)
        .stdout(Stdio::from(std::fs::File::create(log).unwrap()))
        .stderr(Stdio::piped());
    cmd.spawn().expect("cannot spawn racer")
}

fn op_lines(log: &Path) -> Vec<JsonObject> {
    let text = std::fs::read_to_string(log).unwrap();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            parse_json(line).unwrap_or_else(|e| panic!("unparseable driver output {line}: {e}"))
        })
        .filter_map(|value| value.as_object().cloned())
        .filter(|obj| obj.get("type").and_then(JsonValue::as_str) == Some("op"))
        .collect()
}

fn wait_all(children: Vec<(usize, Child, bool)>, logs: &[(usize, PathBuf)]) {
    for (_, mut child, _) in children {
        let status = child.wait().expect("racer wait");
        assert!(
            status.success(),
            "a racer crashed outside an op line ({status}) — refusals are lines, never exits"
        );
    }
    let _ = logs;
}

#[test]
fn g3_two_process_contention() {
    require_node();

    let scratch = TempDir::new("g3-contention").expect("scratch dir");
    let root = scratch.path().join("store-raced");

    // ---- PART 0: bootstrap one record so every round forks at it ---------
    let bootstrap_plan = scratch.path().join("bootstrap.json");
    std::fs::write(
        &bootstrap_plan,
        plan_bytes(
            &root,
            BASE_MS,
            0,
            &[G3Op::Checkpoint {
                head: None,
                promote: false,
            }],
        ),
    )
    .unwrap();
    let mut child = spawn(
        &bootstrap_plan,
        false,
        &scratch.path().join("bootstrap-out.jsonl"),
    );
    assert!(child.wait().expect("bootstrap wait").success());

    // ---- PART 1: synchronized rounds, EXACTLY ONE WINNER -----------------
    // THE ROUND MUTATION IS A NAMED FORK AT THE BOOTSTRAP RECORD: its
    // `head/exists` guard is STATE-based, so exactly one racer can ever win
    // no matter how the lock serializes them (a bare `checkpoint` on an
    // absent head would legitimately succeed twice under serialization —
    // the second attempt finds the head present and MOVES it). Each round:
    for round in 0..ROUNDS {
        let head_name = format!("round-{round}");
        let barrier = scratch.path().join(format!("barrier-{round}"));
        assert!(
            !barrier.exists(),
            "test bug: barrier {round} must not pre-exist"
        );

        // WITNESS THE PRE-STATE before releasing anyone.
        {
            let heads = HeadStoreReader::new(root.join("heads"), root.join("current-head.json"));
            match heads.current() {
                Ok(CurrentHead::Name(value)) => {
                    if value.as_str() == Some(head_name.as_str()) {
                        panic!("pre-state witness failed: {head_name} already current");
                    }
                }
                Ok(_) => {}
                Err(err) => panic!("cannot witness pre-state for round {round}: {err}"),
            }
            if heads.read(&head_name).is_ok() {
                panic!("pre-state witness failed: head {head_name} already exists");
            }
            let before_rows = JournalReader::new(&root)
                .entries()
                .map(|rows| rows.len())
                .unwrap_or(0);

            // Spawn racers AT THE BARRIER: same mutation, same store,
            // same witnessed pre-state (head absent, bootstrap tip fixed).
            let ops = [G3Op::Fork {
                target: "head:main".to_string(),
                name: Some(head_name.clone()),
            }];
            let mut children = Vec::new();
            let mut logs = Vec::new();
            for racer in 0..RACERS {
                let plan_file = scratch.path().join(format!("r{round}-racer-{racer}.json"));
                std::fs::write(
                    &plan_file,
                    plan_bytes_with(&root, BASE_MS, round, &ops, Some(&barrier)),
                )
                .unwrap();
                let log = scratch.path().join(format!("r{round}-out-{racer}.jsonl"));
                let is_node = racer % 2 == 1;
                children.push((racer, spawn(&plan_file, is_node, &log), is_node));
                logs.push((racer, log));
            }

            // RELEASE.
            std::fs::write(&barrier, b"go").unwrap();
            wait_all(children, &logs);

            // EXACTLY ONE WINNER PER ROUND.
            let mut winners = 0usize;
            for (_, log) in &logs {
                for line in op_lines(log) {
                    match line.get("ok").and_then(JsonValue::as_bool) {
                        Some(true) => winners += 1,
                        Some(false) => {
                            let code = line
                                .get("code")
                                .and_then(JsonValue::as_str)
                                .unwrap_or("<none>");
                            assert!(
                                code == "lock/held" || code == "head/exists",
                                "round {round}: losing racer refused UNTYPED ({code})"
                            );
                        }
                        None => panic!("round {round}: op line without verdict"),
                    }
                }
            }
            assert_eq!(
                winners, 1,
                "round {round}: exactly one winner required among {RACERS} simultaneous attempts"
            );

            // Exactly ONE new journal command row; the head exists at the
            // winning record; no reachable checkpoint lost.
            let after_rows = JournalReader::new(&root).entries().expect("journal");
            assert_eq!(
                after_rows.len(),
                before_rows + 1,
                "round {round}: exactly one journaled mutation"
            );
            let heads = HeadStoreReader::new(root.join("heads"), root.join("current-head.json"));
            let winner_head = heads.read(&head_name).expect("winner head must exist");
            assert!(
                winner_head
                    .as_object()
                    .and_then(|o| o.get("checkpoint_id"))
                    .and_then(JsonValue::as_str)
                    .is_some_and(|id| id.len() == 64),
                "round {round}: winner head must point at a record"
            );
            reachability_proof(&root).unwrap_or_else(|e| panic!("round {round}: {e}"));
        }
    }

    // ---- PART 2: free-for-all race ----------------------------------------
    let racing_ops = |driver_index: usize| -> Vec<G3Op> {
        let mut ops = Vec::new();
        for i in 0..FREE_OPS_PER_DRIVER {
            ops.push(G3Op::Checkpoint {
                head: if (i + driver_index).is_multiple_of(3) {
                    Some(format!("racer-{driver_index}"))
                } else {
                    None
                },
                promote: false,
            });
            if i == FREE_OPS_PER_DRIVER / 2 {
                ops.push(G3Op::Fork {
                    target: "head:main".to_string(),
                    name: Some("contended".to_string()),
                });
            }
        }
        ops
    };

    // Baseline BEFORE the free-for-all: part 1 already journaled
    // (1 bootstrap + ROUNDS forks) command rows.
    let commands_before = JournalReader::new(&root)
        .entries()
        .expect("journal before race")
        .iter()
        .filter(|row| {
            row.as_object()
                .and_then(|o| o.get("kind"))
                .and_then(JsonValue::as_str)
                == Some("command")
        })
        .count();

    let mut children = Vec::new();
    let mut logs = Vec::new();
    for driver_index in 0..FREE_DRIVERS {
        let plan_file = scratch
            .path()
            .join(format!("race-plan-{driver_index}.json"));
        std::fs::write(
            &plan_file,
            plan_bytes(&root, BASE_MS, 0, &racing_ops(driver_index)),
        )
        .unwrap();
        let log = scratch
            .path()
            .join(format!("race-out-{driver_index}.jsonl"));
        let is_node = driver_index % 2 == 1;
        children.push((driver_index, spawn(&plan_file, is_node, &log), is_node));
        logs.push((driver_index, log));
    }
    wait_all(children, &logs);

    let mut successes = 0usize;
    let mut attempts = 0usize;
    for (_, log) in &logs {
        for line in op_lines(log) {
            attempts += 1;
            match line.get("ok").and_then(JsonValue::as_bool) {
                Some(true) => successes += 1,
                Some(false) => {
                    // Typed refusals only; an untyped/OS error would be torn
                    // metadata evidence.
                    let code = line
                        .get("code")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("<none>");
                    assert!(
                        matches!(
                            code,
                            "lock/held"
                                | "head/missing"
                                | "store/empty"
                                | "record/missing"
                                | "record/bad-id"
                                | "head/bad-name"
                                | "head/exists"
                        ),
                        "racer refused with an UNTYPED error ({code})"
                    );
                }
                None => panic!("op line without verdict"),
            }
        }
    }

    // Post-mortem: parseable metadata; exactly-one-winner accounting; no
    // reachable checkpoint lost.
    let final_obs = final_observation(&root).expect("raced store must fully parse");
    for head in final_obs
        .as_object()
        .and_then(|o| o.get("heads"))
        .and_then(JsonValue::as_array)
        .expect("heads array")
    {
        assert!(
            head.as_object()
                .and_then(|o| o.get("checkpoint_id"))
                .and_then(JsonValue::as_str)
                .is_some(),
            "no torn head files allowed"
        );
    }
    let journal = JournalReader::new(&root).entries().expect("journal parses");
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
    assert_eq!(seqs.len(), journal.len(), "journal seqs must be unique");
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
        successes,
        command_rows - commands_before,
        "exactly-one-winner: every success journaled once, every loss typed"
    );
    assert!(successes > 0, "at least one mutation must win");

    reachability_proof(&root).expect("reachability after contention");

    eprintln!(
        "contention receipt: part 1 = {ROUNDS} synchronized rounds x {RACERS} racers, \
         exactly one winner each; part 2 = {} attempts, {} winners / {} command rows",
        attempts, successes, command_rows
    );
}
