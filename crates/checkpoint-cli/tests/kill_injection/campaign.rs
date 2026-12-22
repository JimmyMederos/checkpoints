//! Campaign selection, exact coverage accounting, and per-cell diagnostics.

use super::oracle::{self, Action};
use super::trace::{self, KillMode, Position};
use super::worlds::{self, Kind, World};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MODES: [KillMode; 2] = [KillMode::Caller, KillMode::Tree];
const DEFAULT_STRIDE: usize = 32;

struct Scope {
    full: bool,
    stride: usize,
    world: Option<String>,
    mode: Option<String>,
    action: Option<String>,
    matching: Option<String>,
}

fn selection<T: std::fmt::Debug>(key: &str, choices: &[T]) -> Option<String> {
    let value = env::var(key).ok()?;
    assert!(
        choices.iter().any(|choice| format!("{choice:?}") == value),
        "invalid {key}={value}; choices: {choices:?}"
    );
    Some(value)
}

fn included<T: std::fmt::Debug>(selected: &Option<String>, value: T) -> bool {
    selected.as_ref().is_none_or(|s| *s == format!("{value:?}"))
}

impl Scope {
    fn read() -> Self {
        let full = match env::var("CKPT_KILL_FULL").as_deref() {
            Err(_) | Ok("0") => false,
            Ok("1") => true,
            Ok(other) => panic!("CKPT_KILL_FULL must be 0 or 1, got {other}"),
        };
        let supplied_stride = env::var("CKPT_KILL_STRIDE").ok();
        let stride = supplied_stride
            .as_ref()
            .map(|v| v.parse::<usize>().expect("positive CKPT_KILL_STRIDE"))
            .unwrap_or(if full { 1 } else { DEFAULT_STRIDE });
        assert!(stride > 0, "stride must be positive");
        let scope = Self {
            full,
            stride,
            world: selection("CKPT_KILL_WORLD", &Kind::ALL),
            mode: selection("CKPT_KILL_MODE", &MODES),
            action: selection("CKPT_KILL_ACTION", &Action::ALL),
            matching: env::var("CKPT_KILL_MATCH").ok(),
        };
        assert!(
            !full
                || (supplied_stride.is_none()
                    && scope.world.is_none()
                    && scope.mode.is_none()
                    && scope.action.is_none()
                    && scope.matching.is_none()),
            "full coverage cannot be combined with selection overrides"
        );
        scope
    }

    fn positions(&self, positions: &[Position]) -> Vec<Position> {
        let mut processes: BTreeMap<&str, Vec<&Position>> = BTreeMap::new();
        for position in positions {
            processes
                .entry(&position.process)
                .or_default()
                .push(position);
        }
        let mut selected = Vec::new();
        for mut process in processes.into_values() {
            process.sort_by_key(|position| position.mutation);
            let last = process.len() - 1;
            for (i, position) in process.into_iter().enumerate() {
                let matches = self.matching.as_ref().is_none_or(|needle| {
                    position.detail.contains(needle) || position.key().contains(needle)
                });
                // A specific match requests every matching boundary, not a
                // second accidental sample of an already narrow reproduction.
                if matches && (self.matching.is_some() || (i + 1) % self.stride == 0 || i == last) {
                    selected.push(position.clone());
                }
            }
        }
        selected
    }
}

fn artifacts() -> PathBuf {
    let parent = env::var_os("CKPT_KILL_ARTIFACTS")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    fs::create_dir_all(&parent).expect("create artifact parent");
    let tick = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = parent.join(format!("ckpt-kill-{}-{tick}", std::process::id()));
    fs::create_dir(&root).expect("create exclusive owned artifact directory");
    root
}

/// Artifacts under the temporary directory go when the campaign passes and
/// stay, for a diagnosis, when it fails. Under CKPT_KILL_ARTIFACTS the
/// operator chose where they go, and they stay.
fn artifacts_guard(root: &std::path::Path) -> Option<checkpoint_testdir::TestDir> {
    env::var_os("CKPT_KILL_ARTIFACTS")
        .is_none()
        .then(|| checkpoint_testdir::TestDir::adopt(root).keep_on_failure())
}

// Validate the uncrashed fixture. A killed Git helper may legitimately cause
// the production command to fall back to another path during recovery.
fn assert_fixture_path(world: &World) {
    if !world.kind.is_new() {
        return;
    }
    let records = world.records().expect("read completed fixture registry");
    let record = records
        .iter()
        .find(|record| worlds::string(record, &["name"]) == Some(world.name()))
        .expect("completed fixture record");
    let intended = if world.kind == Kind::NewFast {
        "fast"
    } else {
        "git"
    };
    assert_eq!(
        worlds::string(record, &["create", "method"]),
        Some(intended),
        "uncrashed fixture exercised the wrong creation path"
    );
}

pub fn mechanics() {
    if let Err(reason) = trace::available() {
        eprintln!("{reason}");
        return;
    }
    let artifacts = artifacts();
    let _artifacts_guard = artifacts_guard(&artifacts);
    let mut command = std::process::Command::new("python3");
    command
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/kill-injection-selftest.py"
        ))
        .arg(&artifacts)
        .env("PYTHONDONTWRITEBYTECODE", "1");
    let result = worlds::run(command);
    eprintln!("{}", result.text);
    assert_eq!(
        result.code,
        0,
        "controller mechanics failed; artifacts={}",
        artifacts.display()
    );
    fs::remove_dir_all(&artifacts).expect("remove successful mechanics artifacts");
}

pub fn controls() {
    let scope = Scope::read();
    let start = Instant::now();
    let mut scheduled = 0;
    let mut applicable = 0;
    let mut broken = Vec::new();
    eprintln!(
        "CONTROL-SCOPE world={:?} action={:?}",
        scope.world, scope.action
    );
    for kind in Kind::ALL {
        if !included(&scope.world, kind) {
            continue;
        }
        for action in Action::ALL {
            if !included(&scope.action, action) {
                continue;
            }
            scheduled += 1;
            let world = World::new(kind, "control");
            let out = worlds::run(world.command());
            assert_eq!(out.code, 0, "{kind:?} control creation: {}", out.text);
            assert_fixture_path(&world);
            let result = oracle::check(&world, action);
            if result.applicable {
                applicable += 1;
            }
            if !result.applicable {
                eprintln!(
                    "ACTION-NOT-APPLICABLE control/{kind:?}/{action:?}: {:?}",
                    result.skipped
                );
            }
            for rule in result.broken {
                let failure = format!("control/{kind:?}/{action:?}: {rule}\n{}", result.output);
                eprintln!("{failure}");
                broken.push(failure);
            }
        }
    }
    eprintln!(
        "CONTROL-RESULT scheduled={scheduled} checked={applicable} action_not_applicable={} failures={} elapsed_ms={}",
        scheduled - applicable,
        broken.len(),
        start.elapsed().as_millis()
    );
    assert!(
        broken.is_empty(),
        "{} non-crashed oracle control failures",
        broken.len()
    );
}

/// How many positions a counting run of `kind` has at least. A harness that
/// overlooks a call would otherwise just never kill there.
fn fewest_positions(kind: Kind) -> usize {
    match kind {
        Kind::NewFast => 192,
        Kind::NewSlow => 190,
        _ => 1,
    }
}

pub fn run() {
    if let Err(reason) = trace::available() {
        eprintln!("{reason}");
        return;
    }
    let scope = Scope::read();
    let artifacts = artifacts();
    let _artifacts_guard = artifacts_guard(&artifacts);
    let start = Instant::now();
    let mut failures = Vec::new();
    let mut killed = 0;
    let mut checked = 0;
    let mut completed = 0;
    let mut inapplicable = 0;
    eprintln!(
        "KILL-SCOPE full={} stride={} world={:?} mode={:?} action={:?} match={:?} artifacts={}",
        scope.full,
        scope.stride,
        scope.world,
        scope.mode,
        scope.action,
        scope.matching,
        artifacts.display()
    );
    for kind in Kind::ALL {
        if !included(&scope.world, kind) {
            continue;
        }
        let counting_world = World::new(kind, "count");
        let counted = trace::run(
            counting_world.command(),
            &artifacts.join(format!("{kind:?}-count")),
            &counting_world.base,
            None,
        )
        .expect("count production mutating calls");
        assert_eq!(
            counted.code, 0,
            "{kind:?} counting run failed: {}{}",
            counted.stdout, counted.stderr
        );
        assert_fixture_path(&counting_world);
        let fewest = fewest_positions(kind);
        assert!(
            counted.positions.len() >= fewest,
            "{kind:?} has {} positions to kill at, fewer than {fewest}: the harness no longer \
             sees some, or the product makes fewer calls (then lower the number)",
            counted.positions.len()
        );
        let selected = scope.positions(&counted.positions);
        assert!(
            !selected.is_empty(),
            "selection matched no positions for {kind:?}"
        );
        eprintln!(
            "COUNT {kind:?}: total={} selected={} elapsed_ms={}",
            counted.positions.len(),
            selected.len(),
            counted.elapsed_ms
        );
        for (index, position) in counted.positions.iter().enumerate() {
            eprintln!(
                "POSITION {kind:?}/{index} {} mutation={} pid={} cpu={} fingerprint={} {}",
                position.key(),
                position.mutation,
                position.pid,
                position.cpu,
                position.fingerprint,
                position.detail
            );
        }
        drop(counting_world);
        for mode in MODES {
            if !included(&scope.mode, mode) {
                continue;
            }
            for action in Action::ALL {
                if !included(&scope.action, action) {
                    continue;
                }
                let mut hits = Vec::new();
                for (index, position) in selected.iter().enumerate() {
                    let cell = format!("{kind:?}/{mode:?}/{}/{action:?}", position.key());
                    let dir = artifacts.join(format!("{kind:?}-{mode:?}-{action:?}-{index}"));
                    let world = World::new(kind, "cell");
                    let replay = match trace::run(
                        world.command(),
                        &dir,
                        &world.base,
                        Some((position, mode)),
                    ) {
                        Ok(replay) => replay,
                        Err(error) => {
                            let error =
                                format!("{cell}: COVERAGE {error}; counted {}", position.detail);
                            eprintln!("{error}");
                            failures.push(error);
                            continue;
                        }
                    };
                    let Some(hit) = replay.killed else {
                        failures.push(format!("{cell}: COVERAGE requested syscall was not killed"));
                        continue;
                    };
                    killed += 1;
                    hits.push(hit.clone());
                    let result = oracle::check(&world, action);
                    if result.applicable {
                        checked += 1;
                        if result.action_completed {
                            completed += 1;
                        } else {
                            eprintln!("ACTION-INCOMPLETE {cell}: {:?}", result.action_diagnostic);
                        }
                    } else {
                        inapplicable += 1;
                        eprintln!("ACTION-NOT-APPLICABLE {cell}: {:?}", result.skipped);
                    }
                    if result.broken.is_empty() {
                        fs::remove_dir_all(&dir).expect("remove successful owned replay artifacts");
                    } else {
                        let message = format!(
                            "FAIL {cell}\nprocess={} pid={} syscall={} native_ordinal={} mutation={}\n{}\n{}\ninitial ckpt => {}\n{}{}\n{}\nartifacts={}\n",
                            hit.process,
                            hit.pid,
                            hit.syscall,
                            hit.ordinal,
                            hit.mutation,
                            hit.detail,
                            result.broken.join("\n"),
                            replay.code,
                            replay.stdout,
                            replay.stderr,
                            result.output,
                            dir.display()
                        );
                        fs::write(dir.join("failure.txt"), &message).expect("save failure cell");
                        eprintln!("{message}");
                        failures.push(message);
                    }
                }
                if let Err(error) = trace::exact_coverage(&selected, &hits) {
                    let error = format!("{kind:?}/{mode:?}/{action:?}: COVERAGE {error}");
                    eprintln!("{error}");
                    failures.push(error);
                }
                eprintln!(
                    "COVERAGE {kind:?}/{mode:?}/{action:?}: counted={} selected={} killed={}",
                    counted.positions.len(),
                    selected.len(),
                    hits.len()
                );
            }
        }
    }
    let summary = format!(
        "KILL-RESULT full={} killed={killed} checked={checked} actions_completed={completed} action_not_applicable={inapplicable} failures={} elapsed_ms={}\n",
        scope.full,
        failures.len(),
        start.elapsed().as_millis()
    );
    fs::write(artifacts.join("summary.txt"), &summary).expect("save campaign summary");
    eprintln!("{summary}");
    assert!(
        failures.is_empty(),
        "{} failing crash/coverage cells; artifacts={}",
        failures.len(),
        artifacts.display()
    );
}
