//! G3-CONF Lane C — REAL TWO-PROCESS CONTENTION
//! (rust-campaign/G3-CONF-SPEC.md item 3; GATE3-INTERFACES.md §Evidence:
//! "Two-process contention probes (real subprocesses racing for the lock)").
//!
//! THREE proofs, all over real concurrent processes:
//!
//! PART 1 RACE ROUNDS (even rounds) — readiness-rendezvous contention:
//! every racer ACKNOWLEDGES READINESS (writes its marker) before it waits
//! at the barrier; the harness releases only when ALL markers exist, so
//! late-starting racers cannot serialize the round (exit-review P1
//! correction). All racers attempt the SAME named fork at the same
//! witnessed pre-state; exactly ONE succeeds.
//!
//! PART 1 HELD-LOCK ROUNDS (odd rounds) — the lock-loss path PINNED: the
//! designated winner parks INSIDE the fork's lock window (the
//! `fork:under-lock-pre-create` pause seam), its engagement SIGNALLED; the
//! losers are then launched AGAINST the witnessably-held lock and every one
//! must refuse with the TYPED `lock/held` — a removed lock would surface as
//! a success or head/exists here. Two-phase by construction: phase 1 parks
//! the winner, phase 2 launches the losers (a single simultaneous release
//! let a fast loser win the lock first).
//!
//! PART 2 FREE-FOR-ALL — mixed engines race 28 unsynchronized mutations;
//! post-mortem laws: typed refusals only, successes == journal command rows,
//! seqs unique, no torn metadata, full-parent-chain reachability intact.

#![forbid(unsafe_code)]

#[path = "g3_common.rs"]
mod g3;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use checkpoint_conformance::g3norm::{final_observation, reachability_proof, G3Op};
use checkpoint_conformance::tempdir::TempDir;
use checkpoint_format::{parse_json, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::journal::JournalReader;

use g3::{plan_bytes, plan_bytes_ready, require_node};

const BASE_MS: u64 = 1_787_000_000_000;
const ROUNDS: usize = 6;
const RACERS: usize = 4;
const FREE_DRIVERS: usize = 4;
const FREE_OPS_PER_DRIVER: usize = 6;

fn racer_bin(is_node: bool) -> (PathBuf, bool) {
    if is_node {
        (PathBuf::from("node"), true)
    } else {
        (PathBuf::from(env!("CARGO_BIN_EXE_rust-verb")), false)
    }
}

fn driver_command(bin: &Path, is_node: bool, plan_file: &Path) -> Command {
    let mut cmd = Command::new(bin);
    if is_node {
        cmd.arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gen/drive-engine.mjs"));
    }
    cmd.arg(plan_file);
    cmd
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

fn command_row_count(root: &Path) -> usize {
    JournalReader::new(root)
        .entries()
        .map(|rows| {
            rows.iter()
                .filter(|row| {
                    row.as_object()
                        .and_then(|o| o.get("kind"))
                        .and_then(JsonValue::as_str)
                        == Some("command")
                })
                .count()
        })
        .unwrap_or(0)
}

fn await_file(path: &Path, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !path.exists() {
        if std::time::Instant::now() > deadline {
            panic!("{what} never appeared at {path:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn g3_two_process_contention() {
    require_node();

    let scratch = TempDir::new("g3-contention").expect("scratch dir");
    let root = scratch.path().join("store-raced");

    // ---- PART 0: bootstrap one record so every round forks at it ----------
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
    let (bin, node) = racer_bin(false);
    let mut cmd = driver_command(&bin, node, &bootstrap_plan);
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    assert!(cmd
        .spawn()
        .expect("bootstrap")
        .wait()
        .expect("wait")
        .success());

    for round in 0..ROUNDS {
        run_round(&scratch, &root, round);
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

    let commands_before = command_row_count(&root);
    let mut children = Vec::new();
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
        let (bin, node) = racer_bin(is_node);
        let mut cmd = driver_command(&bin, node, &plan_file);
        cmd.stdout(Stdio::from(std::fs::File::create(&log).unwrap()))
            .stderr(Stdio::null());
        children.push((log, cmd.spawn().expect("cannot spawn racer")));
    }
    for (_, mut child) in children {
        assert!(
            child.wait().expect("racer wait").success(),
            "a racer crashed outside an op line — refusals are lines, never exits"
        );
    }

    let mut successes = 0usize;
    let mut attempts = 0usize;
    for driver_index in 0..FREE_DRIVERS {
        for line in op_lines(
            &scratch
                .path()
                .join(format!("race-out-{driver_index}.jsonl")),
        ) {
            attempts += 1;
            match line.get("ok").and_then(JsonValue::as_bool) {
                Some(true) => successes += 1,
                Some(false) => {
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
    assert_eq!(
        successes,
        command_row_count(&root) - commands_before,
        "exactly-one-winner: every success journaled once, every loss typed"
    );
    assert!(successes > 0, "at least one mutation must win");

    reachability_proof(&root).expect("reachability after contention");

    eprintln!(
        "contention receipt: part 1 = {ROUNDS} synchronized rounds x {RACERS} racers \
         (readiness-rendezvous release; held-lock rounds pin 3x lock/held against a \
         witnessably-held lock), exactly one winner each; part 2 = {} attempts, {} winners",
        attempts, successes
    );
}

/// One synchronized round. Even rounds: plain race after the readiness
/// rendezvous. Odd rounds: HELD-LOCK — two-phase, winner parked first.
fn run_round(scratch: &TempDir, root: &Path, round: usize) {
    let held_lock = round % 2 == 1;
    let head_name = format!("round-{round}");
    let barrier = scratch.path().join(format!("barrier-{round}"));
    let release = scratch.path().join(format!("pause-release-{round}"));

    // WITNESS THE PRE-STATE before spawning anyone.
    {
        let heads = HeadStoreReader::new(root.join("heads"), root.join("current-head.json"));
        assert!(
            heads.read(&head_name).is_err(),
            "pre-state witness failed: head {head_name} already exists"
        );
    }
    let commands_before = command_row_count(root);

    let fork_round_head = [G3Op::Fork {
        target: "head:main".to_string(),
        name: Some(head_name.clone()),
    }];

    struct Raced {
        log: PathBuf,
        child: std::process::Child,
    }

    // Spawn one racer. `use_barrier` gates release on the shared barrier;
    // without it the racer executes immediately once spawned.
    let spawn_racer = |index: usize, use_barrier: bool| -> Raced {
        let plan_file = scratch.path().join(format!("r{round}-racer-{index}.json"));
        let ready = scratch.path().join(format!("ready-{round}-{index}"));
        std::fs::write(
            &plan_file,
            plan_bytes_ready(
                root,
                BASE_MS,
                round,
                &fork_round_head,
                use_barrier.then_some(barrier.as_path()),
                Some(ready.as_path()),
            ),
        )
        .unwrap();
        let log = scratch.path().join(format!("r{round}-out-{index}.jsonl"));
        let is_node = index % 2 == 1;

        let (bin, node) = racer_bin(is_node);
        let mut cmd = driver_command(&bin, node, &plan_file);
        cmd.stdout(Stdio::from(std::fs::File::create(&log).unwrap()))
            .stderr(Stdio::piped());
        for name in [
            "CHECKPOINT_ALLOW_PAUSE_POINTS",
            "CHECKPOINT_PAUSE_AT",
            "CHECKPOINT_PAUSE_RELEASE",
            "CHECKPOINT_PAUSE_SIGNAL",
        ] {
            cmd.env_remove(name);
        }
        if held_lock && index == 0 {
            cmd.env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
                .env("CHECKPOINT_PAUSE_AT", "fork:under-lock-pre-create")
                .env(
                    "CHECKPOINT_PAUSE_SIGNAL",
                    scratch.path().join(format!("pause-signal-{round}")),
                )
                .env("CHECKPOINT_PAUSE_RELEASE", &release);
        }
        let child = cmd.spawn().expect("cannot spawn racer");
        Raced { log, child }
    };

    if !held_lock {
        // Plain race: everyone at the line, one release, genuine
        // simultaneous contention.
        let mut racers: Vec<Raced> = (0..RACERS).map(|i| spawn_racer(i, true)).collect();
        for index in 0..RACERS {
            await_file(
                &scratch.path().join(format!("ready-{round}-{index}")),
                &format!("round {round} racer {index} readiness marker"),
            );
        }
        std::fs::write(&barrier, b"go").unwrap();

        for racer in racers.iter_mut() {
            assert!(
                racer.child.wait().expect("racer wait").success(),
                "a racer crashed outside an op line"
            );
        }
        drop(racers);
    } else {
        // PHASE 1: park the designated winner holding the lock.
        let mut winner = spawn_racer(0, true);
        await_file(
            &scratch.path().join(format!("ready-{round}-0")),
            &format!("round {round} winner readiness marker"),
        );
        std::fs::write(&barrier, b"go").unwrap();
        await_file(
            &scratch.path().join(format!("pause-signal-{round}")),
            &format!("round {round} pause engagement signal"),
        );

        // PHASE 2: launch the losers AGAINST the witnessably-held lock.
        let mut losers: Vec<Raced> = (1..RACERS).map(|i| spawn_racer(i, false)).collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        for loser in losers.iter_mut() {
            loop {
                let lines = op_lines(&loser.log);
                if let Some(first) = lines.first() {
                    assert_eq!(
                        first.get("ok").and_then(JsonValue::as_bool),
                        Some(false),
                        "held-lock round {round}: non-winner must LOSE"
                    );
                    assert_eq!(
                        first.get("code").and_then(JsonValue::as_str),
                        Some("lock/held"),
                        "held-lock round {round}: loser must refuse lock/held, got {:?}",
                        first.get("code")
                    );
                    break;
                }
                if std::time::Instant::now() > deadline {
                    panic!("held-lock round {round}: a loser never produced its refusal");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        // Release the winner's pause; its fork lands.
        std::fs::write(&release, b"go").unwrap();
        assert!(
            winner.child.wait().expect("winner wait").success(),
            "the released winner must complete"
        );
        for mut loser in losers {
            assert!(
                loser.child.wait().expect("loser wait").success(),
                "a loser crashed outside an op line"
            );
        }
    }

    // EXACTLY ONE WINNER PER ROUND.
    let mut winners = 0usize;
    for racer_index in 0..RACERS {
        for line in op_lines(
            &scratch
                .path()
                .join(format!("r{round}-out-{racer_index}.jsonl")),
        ) {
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
        "round {round}: exactly one winner required among {RACERS} attempts"
    );

    // Exactly ONE new journal command row; the head exists at a record; no
    // reachable checkpoint lost.
    assert_eq!(
        command_row_count(root),
        commands_before + 1,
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
    reachability_proof(root).unwrap_or_else(|e| panic!("round {round}: {e}"));
}
