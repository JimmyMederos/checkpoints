//! Finite migration-exclusion model, not a migration implementation.
//!
//! Bound: one already-started legacy process, optionally one fresh legacy
//! arrival after the coordinator releases its store lock, two critical
//! sections per process, one symbolic conversion, and no process/coordinator
//! restart. Admission exclusion is an ASSUMED external, persistent authority:
//! this file neither selects nor implements an enforcement mechanism and does
//! not establish crash durability. No schema number or new receipt layout is
//! allocated. No filesystem/process operation or production function is used.
//! Positive witnesses establish reachable completion and meaningful legacy
//! work; they do not prove eventual progress, fairness, or per-state liveness.
//!
//! A legacy actor conditionally has old-format recovery capability after
//! admission/cached validation. In particular, the fresh-actor branch is a
//! hypothetical legacy-capability assumption, NOT a reproduction that any
//! specific old binary can modify any actual new format. Recovery events are
//! modeled old-format receipt mutations, not deletion of new-generation data.
//! Actual historical recovery-before-validation behavior and later rejection
//! of unsupported versions must not be mistaken for a demonstrated sweep.
//!
//! The retained object has an immutable identity. Old pending encoding is a
//! readable recovery root only before symbolic conversion; settlement installs
//! an ordinary root understood on either side. Conversion leaves object bytes
//! intact. Thus the pending control demonstrates missing recovery reachability,
//! not an invented physical deletion. These are conditional protocol-model
//! claims, not evidence that a particular on-disk conversion has these effects.

#![forbid(unsafe_code)]

#[path = "broker_model/common.rs"]
mod common;

use common::{explore, Failure, Report, Step};

const RETAINED_VERSION: u8 = 1;
const CONVERTED_VERSION: u8 = 2;
const STATE_LIMIT: usize = 20_000;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Format {
    Legacy,
    Converted,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Actor {
    Disabled,
    Future,
    Started,
    Prevalidated,
    HoldingFirst,
    RecoveredFirst,
    BetweenLocks,
    HoldingSecond,
    RecoveredSecond,
    Exited,
}

impl Actor {
    fn active(self) -> bool {
        !matches!(self, Self::Disabled | Self::Future | Self::Exited)
    }

    fn holder(self) -> bool {
        matches!(
            self,
            Self::HoldingFirst | Self::RecoveredFirst | Self::HoldingSecond | Self::RecoveredSecond
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Cohort {
    Absent,
    BeforeLock,
    HeldLock,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Lock {
    Free,
    Legacy(usize),
    Coordinator,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Coordinator {
    Idle,
    Fenced,
    StoreLocked,
    PendingSettled,
    Converted,
    Released,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct State {
    actors: [Actor; 2],
    cohort: [Cohort; 2],
    // An assumed persistent external admission barrier, not the store lock.
    admission_closed: bool,
    coordinator: Coordinator,
    lock: Lock,
    format: Format,
    legacy_pending: bool,
    objects: u8,
    ordinary_roots: u8,
    // Observable receipt-mutation events, one bit per actor/critical section.
    legacy_effects: u8,
}

impl State {
    fn initial(two_actors: bool) -> Self {
        Self {
            actors: [
                Actor::Started,
                if two_actors {
                    Actor::Future
                } else {
                    Actor::Disabled
                },
            ],
            cohort: [Cohort::Absent; 2],
            admission_closed: false,
            coordinator: Coordinator::Idle,
            lock: Lock::Free,
            format: Format::Legacy,
            legacy_pending: true,
            objects: RETAINED_VERSION,
            ordinary_roots: 0,
            legacy_effects: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Weakening {
    None,
    StoreLockOnly,
    IgnoreBeforeLockProcess,
    IgnoreHolderProcess,
    SkipPendingSettlement,
    ReopenAfterConversion,
}

fn step(state: &State, action: &'static str, change: impl FnOnce(&mut State)) -> Step<State> {
    let mut next = *state;
    change(&mut next);
    Step { action, next }
}

fn drained(state: &State, weakening: Weakening) -> bool {
    state.actors.iter().enumerate().all(|(index, actor)| {
        !actor.active()
            || (weakening == Weakening::IgnoreBeforeLockProcess
                && state.cohort[index] == Cohort::BeforeLock)
            || (weakening == Weakening::IgnoreHolderProcess
                && state.cohort[index] == Cohort::HeldLock)
    })
}

fn successors(state: &State, weakening: Weakening) -> Vec<Step<State>> {
    let mut out = Vec::new();
    for (index, actor) in state.actors.iter().copied().enumerate() {
        match actor {
            Actor::Future if state.coordinator == Coordinator::Released => {
                if state.admission_closed {
                    out.push(step(
                        state,
                        "future legacy admission refused after store unlock",
                        |_| {},
                    ));
                } else {
                    out.push(step(
                        state,
                        "new legacy actor enters after store unlock",
                        |next| {
                            // Conditional old recovery capability; not a claim
                            // that the current binary skips its format check.
                            next.actors[index] = Actor::Prevalidated;
                        },
                    ));
                }
            }
            Actor::Started => {
                let action = if state.format == Format::Legacy {
                    "already-started process validates legacy format before lock"
                } else {
                    "unvalidated process observes conversion and refuses"
                };
                out.push(step(state, action, |next| {
                    next.actors[index] = if state.format == Format::Legacy {
                        Actor::Prevalidated
                    } else {
                        Actor::Exited
                    };
                }));
            }
            Actor::Prevalidated | Actor::BetweenLocks if state.lock == Lock::Free => {
                let second = actor == Actor::BetweenLocks;
                out.push(step(
                    state,
                    if second {
                        "prevalidated process reacquires store lock"
                    } else {
                        "prevalidated process acquires first store lock"
                    },
                    |next| {
                        next.lock = Lock::Legacy(index);
                        next.actors[index] = if second {
                            Actor::HoldingSecond
                        } else {
                            Actor::HoldingFirst
                        };
                    },
                ));
            }
            Actor::HoldingFirst | Actor::HoldingSecond => {
                let second = actor == Actor::HoldingSecond;
                out.push(step(
                    state,
                    "legacy recovery mutates an old-format receipt",
                    |next| {
                        next.legacy_effects |= 1 << (index * 2 + usize::from(second));
                        if next.legacy_pending {
                            next.ordinary_roots |= RETAINED_VERSION;
                            next.legacy_pending = false;
                        }
                        next.actors[index] = if second {
                            Actor::RecoveredSecond
                        } else {
                            Actor::RecoveredFirst
                        };
                    },
                ));
            }
            Actor::RecoveredFirst => {
                out.push(step(
                    state,
                    "legacy process releases current lock but remains active",
                    |next| {
                        next.lock = Lock::Free;
                        next.actors[index] = Actor::BetweenLocks;
                    },
                ));
            }
            Actor::RecoveredSecond => {
                out.push(step(
                    state,
                    "legacy process exits after its second critical section",
                    |next| {
                        next.lock = Lock::Free;
                        next.actors[index] = Actor::Exited;
                    },
                ));
            }
            _ => {}
        }
        if matches!(
            actor,
            Actor::Started | Actor::Prevalidated | Actor::BetweenLocks
        ) {
            out.push(step(
                state,
                "legacy process exits without another recovery",
                |next| {
                    next.actors[index] = Actor::Exited;
                },
            ));
        }
    }
    match state.coordinator {
        Coordinator::Idle => {
            out.push(step(
                state,
                "coordinator establishes assumed persistent admission exclusion",
                |next| {
                    next.admission_closed = weakening != Weakening::StoreLockOnly;
                    next.coordinator = Coordinator::Fenced;
                    for (index, actor) in state.actors.iter().enumerate() {
                        next.cohort[index] = if actor.holder() {
                            Cohort::HeldLock
                        } else if actor.active() {
                            Cohort::BeforeLock
                        } else {
                            Cohort::Absent
                        };
                    }
                },
            ));
        }
        Coordinator::Fenced => {
            if state.lock == Lock::Free && drained(state, weakening) {
                out.push(step(
                    state,
                    "coordinator acquires store lock after process drain",
                    |next| {
                        next.lock = Lock::Coordinator;
                        next.coordinator = Coordinator::StoreLocked;
                    },
                ));
            } else {
                out.push(step(
                    state,
                    "coordinator waits for active legacy processes",
                    |_| {},
                ));
            }
        }
        Coordinator::StoreLocked => {
            out.push(step(
                state,
                "coordinator settles pending legacy recovery roots",
                |next| {
                    if weakening != Weakening::SkipPendingSettlement {
                        next.ordinary_roots |= RETAINED_VERSION;
                        next.legacy_pending = false;
                    }
                    next.coordinator = Coordinator::PendingSettled;
                },
            ));
        }
        Coordinator::PendingSettled => {
            out.push(step(
                state,
                "symbolic conversion creates converted version and changes decoder",
                |next| {
                    next.format = Format::Converted;
                    next.objects |= CONVERTED_VERSION;
                    next.ordinary_roots |= CONVERTED_VERSION;
                    next.coordinator = Coordinator::Converted;
                },
            ));
        }
        Coordinator::Converted => {
            out.push(step(
                state,
                "coordinator releases store lock after conversion",
                |next| {
                    next.lock = Lock::Free;
                    next.coordinator = Coordinator::Released;
                },
            ));
        }
        Coordinator::Released => {
            if weakening == Weakening::ReopenAfterConversion && state.admission_closed {
                out.push(step(
                    state,
                    "weakened coordinator reopens admission after conversion",
                    |next| {
                        next.admission_closed = false;
                    },
                ));
            }
        }
    }
    out
}

/// This oracle never inspects admission_closed, drained(), cohort membership,
/// or the coordinator's PendingSettled flag. It observes recovery reachability
/// for the required immutable object and actual old-format mutation events.
fn oracle(before: &State, edge: &Step<State>) -> Option<&'static str> {
    let after = &edge.next;
    let readable_roots = after.ordinary_roots
        | if after.format == Format::Legacy && after.legacy_pending {
            RETAINED_VERSION
        } else {
            0
        };
    if after.objects & readable_roots & RETAINED_VERSION != RETAINED_VERSION {
        return Some("retained legacy version has no readable recovery root");
    }
    if before.format == Format::Converted && before.legacy_effects != after.legacy_effects {
        return Some("legacy recovery mutation crossed symbolic conversion");
    }
    None
}

fn model(two_actors: bool, weakening: Weakening) -> Result<Report<State>, Failure<State>> {
    explore(
        State::initial(two_actors),
        |state| successors(state, weakening),
        oracle,
        STATE_LIMIT,
    )
}

#[test]
fn migration_exhausts_one_and_two_actor_protocols_with_reachable_completion() {
    for two_actors in [false, true] {
        let report =
            model(two_actors, Weakening::None).expect("migration model must reach a fixed point");
        report.print(if two_actors {
            "migration-two-actors"
        } else {
            "migration-one-actor"
        });
        for label in [
            "already-started process validates legacy format before lock",
            "prevalidated process acquires first store lock",
            "legacy recovery mutates an old-format receipt",
            "legacy process releases current lock but remains active",
            "prevalidated process reacquires store lock",
            "legacy process exits after its second critical section",
            "coordinator waits for active legacy processes",
            "coordinator settles pending legacy recovery roots",
            "symbolic conversion creates converted version and changes decoder",
            "coordinator releases store lock after conversion",
        ] {
            assert!(
                report.labels.contains_key(label),
                "missing transition: {label}"
            );
        }
        let completed = report
            .trace_where(|state| {
                state.coordinator == Coordinator::Released
                    && state.legacy_effects & 3 == 3
                    && state.actors[0] == Actor::Exited
                    && state.objects & state.ordinary_roots & RETAINED_VERSION == RETAINED_VERSION
            })
            .expect("both actual legacy critical sections and conversion must be reachable");
        println!("WITNESS migration completed after legacy work: {completed:?}");
        let holder = report
            .trace_where(|state| {
                state.coordinator == Coordinator::Fenced
                    && state.cohort[0] == Cohort::HeldLock
                    && state.actors[0] == Actor::BetweenLocks
                    && state.lock == Lock::Free
            })
            .expect("releasing a current lock must leave a drain obligation observable");
        println!("WITNESS migration holder still active after unlock: {holder:?}");
        if two_actors {
            assert!(report
                .labels
                .contains_key("future legacy admission refused after store unlock"));
        }
    }
}

fn counterexample(weakening: Weakening, expected: &'static str, required_labels: &[&str]) {
    let failure = model(true, weakening)
        .expect_err("weakened exclusion must expose an effect or retention counterexample");
    assert_ne!(
        failure.invariant, "state-space limit exceeded",
        "{failure:?}"
    );
    assert_eq!(failure.invariant, expected, "{failure:?}");
    for label in required_labels {
        assert!(
            failure.trace.contains(label),
            "missing required cause {label}: {failure:?}"
        );
    }
    println!(
        "COUNTEREXAMPLE migration {weakening:?}: invariant={}; trace={:?}; before={:?}; after={:?}",
        failure.invariant, failure.trace, failure.before, failure.after
    );
}

const EFFECT: &str = "legacy recovery mutation crossed symbolic conversion";

#[test]
fn migration_control_store_lock_alone_allows_a_new_old_actor() {
    counterexample(
        Weakening::StoreLockOnly,
        EFFECT,
        &[
            "coordinator releases store lock after conversion",
            "new legacy actor enters after store unlock",
        ],
    );
}

#[test]
fn migration_control_ignoring_prelock_process_allows_straddling() {
    counterexample(
        Weakening::IgnoreBeforeLockProcess,
        EFFECT,
        &["already-started process validates legacy format before lock"],
    );
}

#[test]
fn migration_control_ignoring_holder_process_allows_later_reentry() {
    counterexample(
        Weakening::IgnoreHolderProcess,
        EFFECT,
        &[
            "legacy process releases current lock but remains active",
            "prevalidated process reacquires store lock",
        ],
    );
}

#[test]
fn migration_control_unsettled_pending_loses_recovery_reachability() {
    counterexample(
        Weakening::SkipPendingSettlement,
        "retained legacy version has no readable recovery root",
        &["symbolic conversion creates converted version and changes decoder"],
    );
}

#[test]
fn migration_control_reopening_admission_allows_a_new_old_actor() {
    counterexample(
        Weakening::ReopenAfterConversion,
        EFFECT,
        &[
            "weakened coordinator reopens admission after conversion",
            "new legacy actor enters after store unlock",
        ],
    );
}
