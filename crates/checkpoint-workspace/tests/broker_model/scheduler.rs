//! Finite scheduling model for LINUX-DELETION-BROKER section 4.
//!
//! Bounds: one broker mutation, one collector, one publication request, one
//! cancellation, one duplicate request and one duplicate callback. There are
//! no threads, clocks, filesystem effects or transport implementations here.
//! `Crash` stutters: restart/durable-state semantics belong to the lifecycle
//! model, not this lock-order model. Stuttering is never completion progress.
//! Willing completion is existential reachability, not scheduler fairness.
//! A reported lock cycle is an internal wait cycle without an external cancel;
//! cancellation can break some cycles and does not make their lock order sound.

use super::common::{explore, Step};
use std::collections::{HashMap, VecDeque};

const LIMIT: usize = 20_000;
const CYCLE: &str = "internal wait cycle";
const DEADLOCK: &str = "pending completion has no internal progress";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Protocol {
    Safe,
    SnapshotBehindMutation,
    WorkerReacquiresStore,
    WorkerReacquiresGuard,
    CommitBeforePublicationAck,
    AcceptCancelledPublicationAck,
    OmitTerminalUnlock,
    LosePublicationAck,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Broker {
    NeedGuard,
    NeedStore,
    Prepare,
    AwaitPublication,
    AwaitCancellation,
    Commit,
    Done,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Collector {
    NeedStore,
    RequestSnapshot,
    AwaitSnapshot,
    Sweep,
    Done,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Worker {
    Idle,
    Queued,
    NeedStore,
    NeedGuard,
    Publishing,
    PublicationAck,
    CancellationAck,
    LatePublicationAck,
    LostPublicationAck,
    Published,
    Cancelled,
    LatePublished,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Snapshot {
    Idle,
    Pending,
    Ready,
    Consumed,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Owner {
    Free,
    Broker,
    Collector,
    Worker,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct State {
    protocol: Protocol,
    broker: Broker,
    collector: Collector,
    worker: Worker,
    snapshot: Snapshot,
    store: Owner,
    guard: Owner,
    cancellation_requested: bool,
    publication_happened: bool,
    valid_ack_received: bool,
    cancellation_ack_received: bool,
    late_ack_ignored: bool,
    duplicate_request_seen: bool,
    duplicate_callback_seen: bool,
    environment_ready: bool,
}

impl State {
    fn initial(protocol: Protocol, environment_ready: bool) -> Self {
        Self {
            protocol,
            broker: Broker::NeedGuard,
            collector: Collector::NeedStore,
            worker: Worker::Idle,
            snapshot: Snapshot::Idle,
            store: Owner::Free,
            guard: Owner::Free,
            cancellation_requested: false,
            publication_happened: false,
            valid_ack_received: false,
            cancellation_ack_received: false,
            late_ack_ignored: false,
            duplicate_request_seen: false,
            duplicate_callback_seen: false,
            environment_ready,
        }
    }

    fn broker_terminal(&self) -> bool {
        matches!(self.broker, Broker::Done | Broker::Cancelled)
    }

    fn terminal(&self) -> bool {
        self.broker_terminal() && self.collector == Collector::Done
    }

    fn release_broker_locks(&mut self) {
        if self.store == Owner::Broker {
            self.store = Owner::Free;
        }
        if self.guard == Owner::Broker {
            self.guard = Owner::Free;
        }
    }
}

fn push(
    out: &mut Vec<Step<State>>,
    s: &State,
    action: &'static str,
    edit: impl FnOnce(&mut State),
) {
    let mut next = s.clone();
    edit(&mut next);
    out.push(Step { action, next });
}

fn successors(s: &State) -> Vec<Step<State>> {
    let mut out = Vec::new();
    // Explicitly exercise an oracle that cannot count observational/retry noise
    // as progress. These events do not release locks or synthesize acknowledgments.
    for action in ["Query", "Crash", "Cancel"] {
        out.push(Step {
            action,
            next: s.clone(),
        });
    }
    if !s.environment_ready {
        push(&mut out, s, "environment permits publication", |n| {
            n.environment_ready = true
        });
    }
    // After the first recorded duplicate, unlimited retries are stuttering.
    push(
        &mut out,
        s,
        "duplicate request returns same operation",
        |n| {
            n.duplicate_request_seen = true;
        },
    );
    if !s.broker_terminal() && !s.cancellation_requested {
        push(&mut out, s, "request cancellation", |n| {
            n.cancellation_requested = true
        });
    }
    if s.cancellation_requested && !s.broker_terminal() {
        match s.broker {
            Broker::AwaitPublication => push(&mut out, s, "invalidate worker token", |n| {
                n.broker = Broker::AwaitCancellation;
            }),
            Broker::AwaitCancellation => {}
            _ => push(&mut out, s, "cancel before next mutation", |n| {
                n.broker = Broker::Cancelled;
                n.release_broker_locks();
            }),
        }
    }

    if !s.cancellation_requested {
        match s.broker {
            Broker::NeedGuard if s.guard == Owner::Free => {
                push(&mut out, s, "B acquires restore guard", |n| {
                    n.guard = Owner::Broker;
                    n.broker = Broker::NeedStore;
                });
            }
            Broker::NeedStore if s.store == Owner::Free => {
                push(&mut out, s, "B acquires store lock", |n| {
                    n.store = Owner::Broker;
                    n.broker = Broker::Prepare;
                });
            }
            Broker::Prepare => push(&mut out, s, "B issues scoped publication request", |n| {
                n.worker = Worker::Queued;
                n.broker = if n.protocol == Protocol::CommitBeforePublicationAck {
                    // Fault: issuing work is mistaken for receiving its ack.
                    Broker::Commit
                } else {
                    Broker::AwaitPublication
                };
            }),
            Broker::Commit => push(&mut out, s, "B commits acknowledged publication", |n| {
                n.broker = Broker::Done;
                if n.protocol != Protocol::OmitTerminalUnlock {
                    n.release_broker_locks();
                }
            }),
            _ => {}
        }
    }

    match s.collector {
        Collector::NeedStore if s.store == Owner::Free => {
            push(&mut out, s, "GC acquires store lock", |n| {
                n.store = Owner::Collector;
                n.collector = Collector::RequestSnapshot;
            });
        }
        Collector::RequestSnapshot => push(&mut out, s, "GC requests pin snapshot", |n| {
            n.snapshot = Snapshot::Pending;
            n.collector = Collector::AwaitSnapshot;
        }),
        Collector::AwaitSnapshot if s.snapshot == Snapshot::Ready => {
            push(&mut out, s, "GC receives complete snapshot", |n| {
                n.snapshot = Snapshot::Consumed;
                n.collector = Collector::Sweep;
            });
        }
        Collector::Sweep => push(&mut out, s, "GC finishes and unlocks", |n| {
            n.store = Owner::Free;
            n.collector = Collector::Done;
        }),
        _ => {}
    }
    if s.snapshot == Snapshot::Pending
        && (s.protocol != Protocol::SnapshotBehindMutation || s.broker_terminal())
    {
        // The safe read service needs neither the mutation executor nor the
        // restore guard/store lock held by its collector caller.
        push(&mut out, s, "independent pin snapshot RPC replies", |n| {
            n.snapshot = Snapshot::Ready;
        });
    }

    match s.worker {
        Worker::Queued => {
            // A queued/in-flight publication can start before the worker sees
            // cancellation. B keeps its lease/locks until an explicit outcome.
            push(&mut out, s, "U starts scoped publication worker", |n| {
                n.worker = match n.protocol {
                    Protocol::WorkerReacquiresStore => Worker::NeedStore,
                    Protocol::WorkerReacquiresGuard => Worker::NeedGuard,
                    _ => Worker::Publishing,
                };
            });
            if s.broker == Broker::AwaitCancellation {
                push(
                    &mut out,
                    s,
                    "U observes cancellation before publication",
                    |n| {
                        n.worker = Worker::CancellationAck;
                    },
                );
            }
        }
        Worker::NeedStore if s.store == Owner::Free => {
            push(&mut out, s, "U recursively acquires store lock", |n| {
                n.store = Owner::Worker;
                n.worker = Worker::Publishing;
            });
        }
        Worker::NeedGuard if s.guard == Owner::Free => {
            push(&mut out, s, "U recursively acquires restore guard", |n| {
                n.guard = Owner::Worker;
                n.worker = Worker::Publishing;
            });
        }
        Worker::Publishing if s.environment_ready => {
            push(&mut out, s, "U publishes and sends acknowledgment", |n| {
                n.publication_happened = true;
                n.worker = if n.protocol == Protocol::LosePublicationAck {
                    // Fault: the worker has finished publication, but neither
                    // a publication nor a cancellation receipt can reach B.
                    Worker::LostPublicationAck
                } else {
                    Worker::PublicationAck
                };
                if n.store == Owner::Worker {
                    n.store = Owner::Free;
                }
                if n.guard == Owner::Worker {
                    n.guard = Owner::Free;
                }
            });
        }
        Worker::PublicationAck if s.broker == Broker::AwaitPublication => {
            if !s.cancellation_requested {
                push(
                    &mut out,
                    s,
                    "B receives valid publication acknowledgment",
                    |n| {
                        n.valid_ack_received = true;
                        n.worker = Worker::Published;
                        n.broker = Broker::Commit;
                    },
                );
            }
        }
        Worker::PublicationAck if s.broker == Broker::AwaitCancellation => {
            push(
                &mut out,
                s,
                "publication callback arrives with cancelled token",
                |n| {
                    n.worker = Worker::LatePublicationAck;
                },
            );
        }
        Worker::LatePublicationAck => {
            push(
                &mut out,
                s,
                "B ignores late callback and records retained cancellation",
                |n| {
                    n.late_ack_ignored = true;
                    if n.protocol == Protocol::AcceptCancelledPublicationAck {
                        // Fault: a cancelled-token callback is also admitted
                        // as an authoritative ack, despite its late receipt.
                        n.valid_ack_received = true;
                    }
                    n.worker = Worker::LatePublished;
                    n.broker = Broker::Cancelled;
                    n.release_broker_locks();
                },
            );
        }
        Worker::CancellationAck => {
            push(
                &mut out,
                s,
                "B receives explicit worker cancellation acknowledgment",
                |n| {
                    n.cancellation_ack_received = true;
                    n.worker = Worker::Cancelled;
                    n.broker = Broker::Cancelled;
                    n.release_broker_locks();
                },
            );
        }
        _ => {}
    }
    if matches!(
        s.worker,
        Worker::Published | Worker::Cancelled | Worker::LatePublished
    ) && !s.duplicate_callback_seen
    {
        push(
            &mut out,
            s,
            "duplicate worker callback returns recorded outcome",
            |n| {
                n.duplicate_callback_seen = true;
            },
        );
    }
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Actor {
    Broker = 0,
    Collector = 1,
    Worker = 2,
    SnapshotService = 3,
    Environment = 4,
}

fn lock_actor(owner: Owner) -> Option<Actor> {
    match owner {
        Owner::Free => None,
        Owner::Broker => Some(Actor::Broker),
        Owner::Collector => Some(Actor::Collector),
        Owner::Worker => Some(Actor::Worker),
    }
}

fn wait_graph(s: &State) -> Vec<(Actor, Actor)> {
    let mut edges = Vec::new();
    let mut lock_wait = |actor, owner| {
        if let Some(holder) = lock_actor(owner) {
            edges.push((actor, holder));
        }
    };
    if !s.cancellation_requested {
        match s.broker {
            Broker::NeedGuard => lock_wait(Actor::Broker, s.guard),
            Broker::NeedStore => lock_wait(Actor::Broker, s.store),
            _ => {}
        }
    }
    if s.collector == Collector::NeedStore {
        lock_wait(Actor::Collector, s.store);
    }
    match s.worker {
        Worker::NeedStore => lock_wait(Actor::Worker, s.store),
        Worker::NeedGuard => lock_wait(Actor::Worker, s.guard),
        _ => {}
    }
    if matches!(
        s.broker,
        Broker::AwaitPublication | Broker::AwaitCancellation
    ) {
        edges.push((Actor::Broker, Actor::Worker));
    }
    if s.collector == Collector::AwaitSnapshot && s.snapshot == Snapshot::Pending {
        edges.push((Actor::Collector, Actor::SnapshotService));
    }
    if s.snapshot == Snapshot::Pending
        && s.protocol == Protocol::SnapshotBehindMutation
        && !s.broker_terminal()
    {
        edges.push((Actor::SnapshotService, Actor::Broker));
    }
    if s.worker == Worker::Publishing && !s.environment_ready {
        edges.push((Actor::Worker, Actor::Environment));
    }
    edges
}

fn internal_cycle(s: &State) -> bool {
    // Floyd-Warshall on four internal actors; the external environment is
    // deliberately not a lock holder capable of forming an internal cycle.
    let mut reachable = [[false; 4]; 4];
    for (from, to) in wait_graph(s) {
        if from != Actor::Environment && to != Actor::Environment {
            reachable[from as usize][to as usize] = true;
        }
    }
    for via in 0..4 {
        for from in 0..4 {
            for to in 0..4 {
                reachable[from][to] |= reachable[from][via] && reachable[via][to];
            }
        }
    }
    (0..4).any(|actor| reachable[actor][actor])
}

fn internal_progress(s: &State, step: &Step<State>) -> bool {
    step.next != *s && step.action != "environment permits publication"
}

fn oracle(before: &State, step: &Step<State>) -> Option<&'static str> {
    let s = &step.next;
    if s.broker == Broker::Done
        && (!s.publication_happened || !s.valid_ack_received || s.cancellation_requested)
    {
        return Some("commit lacks a valid uncancelled publication acknowledgment");
    }
    if before.broker_terminal() && s.broker != before.broker {
        return Some("late or duplicate request changed terminal broker outcome");
    }
    if s.late_ack_ignored && (!s.publication_happened || s.valid_ack_received) {
        return Some("late publication callback became a valid acknowledgment");
    }
    if s.broker_terminal() && (s.store == Owner::Broker || s.guard == Owner::Broker) {
        return Some("terminal broker retained its mutation locks");
    }
    if internal_cycle(s) {
        return Some(CYCLE);
    }
    let external_wait = wait_graph(s)
        .iter()
        .any(|(_, to)| *to == Actor::Environment);
    if !s.terminal()
        && !external_wait
        && !successors(s).iter().any(|next| internal_progress(s, next))
    {
        return Some(DEADLOCK);
    }
    None
}

fn assert_willing_completion(states: &[State]) {
    let indices: HashMap<State, usize> = states.iter().cloned().zip(0..).collect();
    let mut predecessors = vec![Vec::new(); states.len()];
    let mut reaches_completion = vec![false; states.len()];
    let mut queue = VecDeque::new();
    for (index, s) in states.iter().enumerate() {
        if s.terminal() {
            reaches_completion[index] = true;
            queue.push_back(index);
        }
        for step in successors(s) {
            // A live, uncancelled request must be able to finish successfully;
            // cancelling it cannot disguise an otherwise wedged publication.
            if step.next == *s || step.action == "request cancellation" {
                continue;
            }
            let next = indices
                .get(&step.next)
                .expect("exploration omitted a successor");
            predecessors[*next].push(index);
        }
    }
    while let Some(index) = queue.pop_front() {
        for &previous in &predecessors[index] {
            if !reaches_completion[previous] {
                reaches_completion[previous] = true;
                queue.push_back(previous);
            }
        }
    }
    for (index, s) in states.iter().enumerate() {
        assert!(
            reaches_completion[index],
            "no willing completion from {s:?}"
        );
    }
}

#[test]
fn scheduler_independent_snapshot_and_scoped_publication_complete() {
    let report = explore(
        State::initial(Protocol::Safe, true),
        successors,
        oracle,
        LIMIT,
    )
    .unwrap_or_else(|failure| panic!("COUNTEREXAMPLE {failure:?}"));
    report.print("scheduler-safe");
    assert_willing_completion(&report.states);
    assert!(report
        .states
        .iter()
        .any(|s| s.broker == Broker::Done && s.collector == Collector::Done));
    assert!(report.states.iter().any(|s| s.cancellation_ack_received));
    assert!(report.states.iter().any(|s| s.late_ack_ignored));
    assert!(report
        .states
        .iter()
        .any(|s| s.duplicate_request_seen && s.duplicate_callback_seen));
}

#[test]
fn scheduler_environment_wait_is_not_internal_deadlock() {
    let report = explore(
        State::initial(Protocol::Safe, false),
        successors,
        oracle,
        LIMIT,
    )
    .unwrap_or_else(|failure| panic!("COUNTEREXAMPLE {failure:?}"));
    report.print("scheduler-environment");
    assert_willing_completion(&report.states);
    let held = report
        .states
        .iter()
        .find(|s| {
            s.broker == Broker::AwaitPublication
                && s.worker == Worker::Publishing
                && !s.environment_ready
                && !s.cancellation_requested
                && s.collector == Collector::NeedStore
                && s.duplicate_request_seen
        })
        .expect("external-wait boundary was not reached");
    assert!(!internal_cycle(held));
    assert!(wait_graph(held).contains(&(Actor::Worker, Actor::Environment)));
    // With cancellation and external release withheld, Query/Crash/Cancel can
    // keep arriving forever. They do not turn that environmental wait into
    // either internal progress or an internal deadlock.
    assert!(!successors(held)
        .iter()
        .any(|step| { internal_progress(held, step) && step.action != "request cancellation" }));
}

fn reject_control(protocol: Protocol, label: &'static str) {
    let failure = explore(State::initial(protocol, true), successors, oracle, LIMIT)
        .expect_err("control unexpectedly lacks an internal cycle");
    assert_ne!(failure.invariant, "state-space limit exceeded");
    assert_eq!(failure.invariant, CYCLE);
    println!(
        "COUNTEREXAMPLE {label}: invariant={} trace={:?} wait_graph={:?}",
        failure.invariant,
        failure.trace,
        wait_graph(&failure.after)
    );
}

#[test]
fn scheduler_control_snapshot_behind_mutation_queue_cycles() {
    reject_control(Protocol::SnapshotBehindMutation, "snapshot-behind-mutation");
}

#[test]
fn scheduler_control_publication_reacquires_store_cycles() {
    reject_control(
        Protocol::WorkerReacquiresStore,
        "publication-reacquires-store",
    );
}

#[test]
fn scheduler_control_publication_reacquires_restore_guard_cycles() {
    reject_control(
        Protocol::WorkerReacquiresGuard,
        "publication-reacquires-guard",
    );
}

fn reject_state_control(protocol: Protocol, expected: &'static str, label: &'static str) {
    let failure = explore(State::initial(protocol, true), successors, oracle, LIMIT)
        .expect_err("state-transition control unexpectedly passed");
    assert_ne!(failure.invariant, "state-space limit exceeded");
    assert_eq!(failure.invariant, expected);
    assert!(!failure.trace.is_empty());
    println!(
        "COUNTEREXAMPLE {label}: invariant={} trace={:?} before={:?} after={:?}",
        failure.invariant, failure.trace, failure.before, failure.after
    );
}

#[test]
fn scheduler_control_commit_before_publication_ack_is_rejected() {
    reject_state_control(
        Protocol::CommitBeforePublicationAck,
        "commit lacks a valid uncancelled publication acknowledgment",
        "commit-before-publication-ack",
    );
}

#[test]
fn scheduler_control_accepting_cancelled_late_ack_is_rejected() {
    reject_state_control(
        Protocol::AcceptCancelledPublicationAck,
        "late publication callback became a valid acknowledgment",
        "accept-cancelled-publication-ack",
    );
}

#[test]
fn scheduler_control_omitting_terminal_unlock_is_rejected() {
    reject_state_control(
        Protocol::OmitTerminalUnlock,
        "terminal broker retained its mutation locks",
        "omit-terminal-unlock",
    );
}

#[test]
fn scheduler_control_lost_publication_ack_reports_noncycle_deadlock() {
    let failure = explore(
        State::initial(Protocol::LosePublicationAck, true),
        successors,
        oracle,
        LIMIT,
    )
    .expect_err("lost publication callback unexpectedly completed");
    assert_ne!(failure.invariant, "state-space limit exceeded");
    assert_eq!(failure.invariant, DEADLOCK);
    assert_eq!(failure.after.worker, Worker::LostPublicationAck);
    assert_eq!(failure.after.broker, Broker::AwaitCancellation);
    assert!(failure.after.publication_happened);
    assert!(!failure.after.valid_ack_received);
    assert!(!internal_cycle(&failure.after));
    assert!(failure
        .trace
        .contains(&"U publishes and sends acknowledgment"));
    assert!(successors(&failure.after)
        .iter()
        .all(|step| step.next == failure.after));
    println!(
        "COUNTEREXAMPLE lost-publication-ack: invariant={} trace={:?} before={:?} after={:?}",
        failure.invariant, failure.trace, failure.before, failure.after
    );
}
