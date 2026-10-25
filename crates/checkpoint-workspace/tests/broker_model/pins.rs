//! Pin lifetime only: one operation, two generations, one later pass, one GC,
//! and at most one broker crash/restart. This is an in-memory protocol model,
//! not a filesystem, durability, capture-consistency, or legacy-GC proof.
//!
//! Snapshot IDs, checkpoint/manifest/payload object IDs, and mutable heads are
//! different things. The two edited versions have different snapshot IDs even
//! though the product might display the same original path for both of them.
//! Their bytes are stable within this model; the leaf model covers comparison
//! and the documented late-write residual. Snapshot publication and each
//! locked store action are abstract atomic operations. Journal and parent
//! intent append/flush boundaries remain separate. The GC owns the store lock
//! from snapshot through sweep; a broker crash does not kill the GC process.
//!
//! Unflushed records disappear on crash. Durable records, published objects,
//! completed effects, and heads survive. Temporary extra pins and unavailable
//! service may retain everything indefinitely; that is a legal outcome. Only
//! normal retention after durable completion and release may collect rescues.

use super::common::{explore, Report, Step};

type Snapshots = u8;
type Objects = u16;
type Binding = (u8, u8); // immutable operation/pass ID and plan digest

const INITIAL: Snapshots = 1;
const RETAINED: Snapshots = 2;
const NEWCOMER: Snapshots = 4;
const LATER: Snapshots = RETAINED | NEWCOMER;
const ALL: Snapshots = INITIAL | LATER;
const OPERATION: Binding = (1, 11);
const PASS: Binding = (2, 22);
const OTHER_OPERATION_PLAN: Binding = (1, 12);
const OTHER_PASS_PLAN: Binding = (2, 23);
const SHARED_METADATA: Objects = 1 << 9;
const GARBAGE: Objects = 1 << 10;
const LIMIT: usize = 100_000;

/// Each row has distinct checkpoint, manifest and byte-object IDs; only the
/// last metadata object is shared. No bit represents a pathname.
fn closure(ids: Snapshots) -> Objects {
    let rows = [0b111, 0b111 << 3, 0b111 << 6];
    let mut objects = 0;
    for (index, row) in rows.into_iter().enumerate() {
        if ids & (1 << index) != 0 {
            objects |= row | SHARED_METADATA;
        }
    }
    objects
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Extension {
    binding: Binding,
    retained: Snapshots,
    newcomer: Snapshots,
}

impl Extension {
    fn ids(self) -> Snapshots {
        self.retained | self.newcomer
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Append {
    Initial(Binding),
    Extend(Extension),
    Release,
}

/// Immutable committed prefix: release leaves the identity/generation history
/// as a tombstone. The extension adds IDs rather than rewriting generation 1.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Journal {
    initial: Option<Binding>,
    extension: Option<Extension>,
    released: bool,
}

impl Journal {
    fn ids(self) -> Snapshots {
        if self.released {
            0
        } else {
            self.initial.map_or(0, |_| INITIAL) | self.extension.map_or(0, Extension::ids)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Parent {
    Absent,
    Initial,
    Later,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Lock {
    Free,
    Begin,
    Extend,
    Release,
    Gc,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Service {
    Online,
    Offline,
    MissingRegistry,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Gc {
    NotStarted,
    Locked,
    // Keep the heads observed at snapshot time for the positive witness. A
    // later head move cannot manufacture evidence that GC honored the pin.
    Snapshot(Snapshots, Snapshots),
    Marked(Objects, Snapshots),
    Swept(Objects, Snapshots),
    Refused,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct State {
    journal: Journal,
    pending_pin: Option<Append>,
    working_pass: Option<Binding>,
    parent: Parent,
    pending_parent: Option<Parent>,
    objects: Objects,
    heads: Snapshots,
    // Physical facts, surviving restart: first-pass work left two different
    // edited versions; a later disposition consumes each version separately.
    moved: bool,
    consumed: Snapshots,
    lock: Lock,
    service: Service,
    crashed: bool,
    gc: Gc,
}

impl State {
    fn initial() -> Self {
        Self {
            journal: Journal {
                initial: None,
                extension: None,
                released: false,
            },
            pending_pin: None,
            working_pass: None,
            parent: Parent::Absent,
            pending_parent: None,
            objects: closure(INITIAL) | GARBAGE,
            heads: INITIAL,
            moved: false,
            consumed: 0,
            lock: Lock::Free,
            service: Service::Online,
            crashed: false,
            gc: Gc::NotStarted,
        }
    }

    fn has(&self, ids: Snapshots) -> bool {
        self.objects & closure(ids) == closure(ids)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Bug {
    None,
    IgnoreActivePin,
    UnavailableMeansEmpty,
    ResumeBeforeExtensionFlush,
    DropPriorGeneration,
    FlattenVersions,
    ReleaseEarly,
}

fn step(state: &State, action: &'static str, change: impl FnOnce(&mut State)) -> Step<State> {
    let mut next = *state;
    change(&mut next);
    Step { action, next }
}

fn request(state: &State, later: bool, supplied: Binding) -> Option<Step<State>> {
    let existing = if later {
        state
            .journal
            .extension
            .map(|record| record.binding)
            .or(state.working_pass)
    } else {
        state.journal.initial.or(match state.pending_pin {
            Some(Append::Initial(binding)) => Some(binding),
            _ => None,
        })
    };
    if let Some(existing) = existing {
        let action = match (later, supplied == existing, state.journal.released) {
            (_, false, _) => "request conflict: immutable binding refused",
            (false, true, true) => "request duplicate: completion tombstone",
            (false, true, false) => "request duplicate: initial query, no new operation",
            (true, true, _) => "request duplicate: same later pass, no new generation",
        };
        return Some(step(state, action, |_| {}));
    }
    if state.service != Service::Online || state.lock != Lock::Free {
        return None;
    }
    if !later && supplied == OPERATION && state.has(INITIAL) {
        return Some(step(state, "append initial PIN under store lock", |next| {
            next.lock = Lock::Begin;
            next.pending_pin = Some(Append::Initial(supplied));
        }));
    }
    if later
        && supplied == PASS
        && state.parent == Parent::Initial
        && state.moved
        && state.consumed == 0
    {
        return Some(step(state, "BeginPass acquires store lock", |next| {
            next.lock = Lock::Extend;
            next.working_pass = Some(supplied);
        }));
    }
    None
}

fn successors(state: &State, bug: Bug) -> Vec<Step<State>> {
    let mut out = Vec::new();
    for (later, binding) in [
        (false, OPERATION),
        (false, OTHER_OPERATION_PLAN),
        (true, PASS),
        (true, OTHER_PASS_PLAN),
    ] {
        if let Some(request) = request(state, later, binding) {
            out.push(request);
        }
    }
    if state.service == Service::Online {
        if state.lock == Lock::Extend && state.pending_pin.is_none() {
            if !state.has(LATER) {
                out.push(step(
                    state,
                    "publish two distinct recovery snapshots",
                    |next| {
                        next.objects |= closure(LATER);
                    },
                ));
            } else if state.journal.extension.is_none() {
                out.push(step(state, "append PIN_EXTEND generation 2", |next| {
                    next.pending_pin = Some(Append::Extend(Extension {
                        binding: state.working_pass.unwrap(),
                        retained: if bug == Bug::FlattenVersions {
                            NEWCOMER
                        } else {
                            RETAINED
                        },
                        newcomer: NEWCOMER,
                    }));
                }));
            }
        }
        if let Some(record) = state.pending_pin {
            let action = match record {
                Append::Initial(_) => "flush initial PIN",
                Append::Extend(_) => "flush PIN_EXTEND generation 2",
                Append::Release => "flush RELEASE",
            };
            out.push(step(state, action, |next| {
                match record {
                    Append::Initial(binding) => next.journal.initial = Some(binding),
                    Append::Extend(extension) => next.journal.extension = Some(extension),
                    Append::Release => next.journal.released = true,
                }
                next.pending_pin = None;
            }));
        }
        let unlock = match state.lock {
            Lock::Begin => state.journal.initial.is_some(),
            Lock::Extend => state.journal.extension.is_some(),
            Lock::Release => state.journal.released,
            _ => false,
        };
        if unlock && state.pending_pin.is_none() {
            out.push(step(state, "release broker store lock", |next| {
                next.lock = Lock::Free;
                next.working_pass = None;
            }));
        }
        if state.lock == Lock::Free && state.pending_parent.is_none() {
            let target = match state.parent {
                Parent::Absent if state.journal.initial.is_some() => Some(Parent::Initial),
                Parent::Initial if state.journal.extension.is_some() => Some(Parent::Later),
                Parent::Later if state.consumed == LATER && state.heads == ALL => {
                    Some(Parent::Complete)
                }
                _ => None,
            };
            if let Some(target) = target {
                let action = match target {
                    Parent::Initial => "append initial parent intent",
                    Parent::Later => "append later parent intent",
                    Parent::Complete => "append parent COMPLETE",
                    Parent::Absent => unreachable!(),
                };
                out.push(step(state, action, |next| {
                    next.pending_parent = Some(target)
                }));
            }
        }
        if let Some(target) = state.pending_parent {
            let action = match target {
                Parent::Initial => "flush initial parent intent",
                Parent::Later => "flush later parent intent",
                Parent::Complete => "flush parent COMPLETE",
                Parent::Absent => unreachable!(),
            };
            out.push(step(state, action, |next| {
                next.parent = target;
                next.pending_parent = None;
            }));
        }
        if state.lock == Lock::Free && state.parent == Parent::Initial && !state.moved {
            out.push(step(
                state,
                "first pass retains old edit and source newcomer",
                |next| {
                    next.moved = true;
                },
            ));
        }
        let normal_resume = state.lock == Lock::Free
            && state.parent == Parent::Later
            && state.journal.extension.is_some();
        let premature_resume = bug == Bug::ResumeBeforeExtensionFlush
            && matches!(state.pending_pin, Some(Append::Extend(_)));
        if state.moved && (normal_resume || premature_resume) {
            for (version, action) in [
                (RETAINED, "later effect consumes retained-old version"),
                (NEWCOMER, "later effect consumes source-newcomer version"),
            ] {
                if state.consumed & version == 0 {
                    out.push(step(state, action, |next| next.consumed |= version));
                }
            }
        }
        if state.lock == Lock::Free
            && state.consumed == LATER
            && state.heads != ALL
            && state.has(ALL)
        {
            out.push(step(
                state,
                "persist ordinary rescue heads before completion",
                |next| {
                    next.heads = ALL;
                },
            ));
        }
        let may_release = state.parent == Parent::Complete && state.heads == ALL;
        if state.lock == Lock::Free
            && state.journal.initial.is_some()
            && !state.journal.released
            && (may_release || (bug == Bug::ReleaseEarly && state.moved && state.consumed != LATER))
        {
            out.push(step(state, "append RELEASE under store lock", |next| {
                next.lock = Lock::Release;
                next.pending_pin = Some(Append::Release);
            }));
        }
        if !state.crashed {
            let action = match state.pending_pin {
                Some(Append::Initial(_)) => "crash before initial PIN flush",
                Some(Append::Extend(_)) => "crash before PIN_EXTEND flush",
                Some(Append::Release) => "crash before RELEASE flush",
                None => match state.pending_parent {
                    Some(Parent::Initial) => "crash before initial parent intent flush",
                    Some(Parent::Later) => "crash before later parent intent flush",
                    Some(Parent::Complete) => "crash before parent COMPLETE flush",
                    _ if state.journal.extension.is_some() && state.parent == Parent::Initial => {
                        "crash after PIN_EXTEND before parent intent"
                    }
                    _ if state.parent == Parent::Complete && !state.journal.released => {
                        "crash after COMPLETE before RELEASE"
                    }
                    _ => "crash at durable boundary",
                },
            };
            out.push(step(state, action, |next| {
                next.crashed = true;
                next.service = Service::Offline;
                next.pending_pin = None;
                next.pending_parent = None;
                next.working_pass = None;
                if next.lock != Lock::Gc {
                    next.lock = Lock::Free;
                }
            }));
        }
        if state.lock == Lock::Free {
            out.push(step(state, "broker registry becomes unavailable", |next| {
                next.service = Service::MissingRegistry;
                next.pending_parent = None;
            }));
        }
    } else if state.service == Service::Offline {
        out.push(step(state, "restart from durable journal prefix", |next| {
            next.service = Service::Online;
        }));
    }
    // Head updates are separate locked transactions. Moving a name cannot move
    // the immutable snapshot ID named by a committed pin generation.
    if state.lock == Lock::Free {
        if state.heads != 0 {
            out.push(step(
                state,
                "expire ordinary heads under store lock",
                |next| next.heads = 0,
            ));
        }
        if state.heads != NEWCOMER && state.has(NEWCOMER) {
            out.push(step(
                state,
                "move mutable head to newcomer snapshot",
                |next| next.heads = NEWCOMER,
            ));
        }
        if state.gc == Gc::NotStarted {
            out.push(step(state, "GC acquires store lock", |next| {
                next.lock = Lock::Gc;
                next.gc = Gc::Locked;
            }));
        }
    }
    match state.gc {
        Gc::Locked => {
            if state.service != Service::Online && bug != Bug::UnavailableMeansEmpty {
                out.push(step(
                    state,
                    "GC refuses unavailable broker registry",
                    |next| {
                        next.gc = Gc::Refused;
                        next.lock = Lock::Free;
                    },
                ));
            } else {
                let pins = if state.service != Service::Online || bug == Bug::IgnoreActivePin {
                    0
                } else if bug == Bug::DropPriorGeneration {
                    state
                        .journal
                        .extension
                        .filter(|_| !state.journal.released)
                        .map_or(state.journal.ids(), Extension::ids)
                } else {
                    state.journal.ids()
                };
                out.push(step(
                    state,
                    "GC snapshots immutable roots under store lock",
                    |next| {
                        next.gc = Gc::Snapshot(state.heads | pins, state.heads);
                    },
                ));
            }
        }
        Gc::Snapshot(ids, heads) => out.push(step(state, "GC marks snapshot closure", |next| {
            next.gc = Gc::Marked(closure(ids), heads);
        })),
        Gc::Marked(marked, heads) => out.push(step(
            state,
            "GC sweeps while retaining store lock",
            |next| {
                next.objects &= marked;
                next.gc = Gc::Swept(marked, heads);
                next.lock = Lock::Free;
            },
        )),
        _ => {}
    }
    out
}

/// Independent recovery obligations: the original rescue until completed
/// release, both actual edited versions once their pass is durably bound, and
/// any edited payload whose live/retained copy an effect already consumed.
/// These IDs do not come from the possibly faulty extension's mapping or GC's
/// root list, and no `verified`/`pin_ready` guard supplies the expected answer.
fn obligations(state: &State) -> Snapshots {
    if state.journal.initial.is_none()
        || (state.parent == Parent::Complete && state.journal.released)
    {
        return 0;
    }
    INITIAL
        | state.consumed
        | if state.journal.extension.is_some() || state.parent == Parent::Later {
            LATER
        } else {
            0
        }
}

fn oracle(before: &State, edge: &Step<State>) -> Option<&'static str> {
    let after = &edge.next;
    let required = obligations(after);
    let pinned = closure(after.journal.ids());
    if after.parent == Parent::Complete && (!after.moved || after.consumed != LATER) {
        return Some("parent completed with retained recovery versions outstanding");
    }
    if after.moved && after.journal.initial.is_none() {
        return Some("first effects started without durable initial rescue binding");
    }
    if required & INITIAL != 0 && pinned & closure(INITIAL) != closure(INITIAL) {
        return Some("nonterminal parent lost original rescue pin");
    }
    if after.journal.extension.is_some()
        && required & LATER != 0
        && pinned & closure(LATER) != closure(LATER)
    {
        return Some("distinct retained and newcomer recovery snapshots collapsed");
    }
    if after.consumed != 0
        && required != 0
        && pinned & closure(after.consumed) != closure(after.consumed)
    {
        return Some("resumed effects consumed unpinned recovery objects");
    }
    if after.parent == Parent::Later && pinned & closure(LATER) != closure(LATER) {
        return Some("durable parent intent names an unpinned recovery set");
    }
    if after.objects & closure(required) != closure(required) {
        return Some("live recovery objects were collected");
    }
    if let Gc::Marked(marked, _) = after.gc {
        if marked & closure(required) != closure(required) {
            return Some("GC mark omits live recovery objects");
        }
    }
    if matches!(after.gc, Gc::Locked | Gc::Snapshot(_, _) | Gc::Marked(_, _))
        && after.lock != Lock::Gc
    {
        return Some("GC released the shared store lock before sweep or refusal");
    }
    if before.journal.initial.is_some() && before.journal.initial != after.journal.initial {
        return Some("initial immutable operation binding was rewritten");
    }
    if before.journal.extension.is_some() && before.journal.extension != after.journal.extension {
        return Some("committed later generation was rewritten");
    }
    if edge.action.starts_with("request ") && before != after {
        return Some("duplicate or conflicting request changed the operation");
    }
    if edge.action.starts_with("crash ") || edge.action == "restart from durable journal prefix" {
        if before.journal != after.journal
            || before.parent != after.parent
            || before.objects != after.objects
            || before.heads != after.heads
            || before.moved != after.moved
            || before.consumed != after.consumed
        {
            return Some("restart lost a durable recovery fact");
        }
    }
    None
}

fn model(bug: Bug) -> Result<Report<State>, super::common::Failure<State>> {
    explore(
        State::initial(),
        |state| successors(state, bug),
        oracle,
        LIMIT,
    )
}

#[test]
fn pins_exhaust_durable_generations_gc_crashes_and_requests() {
    let report = model(Bug::None).expect("bounded pin model must reach a fixed point");
    report.print("pins");
    for action in [
        "flush initial PIN",
        "publish two distinct recovery snapshots",
        "flush PIN_EXTEND generation 2",
        "flush later parent intent",
        "later effect consumes retained-old version",
        "later effect consumes source-newcomer version",
        "flush parent COMPLETE",
        "flush RELEASE",
        "GC sweeps while retaining store lock",
        "GC refuses unavailable broker registry",
        "move mutable head to newcomer snapshot",
        "request duplicate: initial query, no new operation",
        "request duplicate: same later pass, no new generation",
        "request duplicate: completion tombstone",
        "request conflict: immutable binding refused",
        "crash before initial PIN flush",
        "crash before PIN_EXTEND flush",
        "crash before RELEASE flush",
        "crash before initial parent intent flush",
        "crash before later parent intent flush",
        "crash before parent COMPLETE flush",
        "crash after PIN_EXTEND before parent intent",
        "crash after COMPLETE before RELEASE",
        "restart from durable journal prefix",
    ] {
        assert!(
            report.labels.contains_key(action),
            "missing transition: {action}"
        );
    }
    for (name, predicate) in [
        (
            "durable extra generation survives crash before intent",
            (|s: &State| {
                s.service == Service::Offline
                    && s.parent == Parent::Initial
                    && s.journal.extension.is_some()
                    && s.has(ALL)
            }) as fn(&State) -> bool,
        ),
        (
            "active pins preserve all versions after moved-head GC",
            |s: &State| {
                matches!(s.gc, Gc::Swept(marked, NEWCOMER) if marked & closure(ALL) == closure(ALL))
                    && s.journal.extension.is_some()
                    && s.parent != Parent::Complete
                    && s.has(ALL)
                    && s.objects & GARBAGE == 0
            },
        ),
        (
            "offline broker refuses GC without losing rescue",
            |s: &State| {
                s.gc == Gc::Refused
                    && s.service == Service::Offline
                    && s.journal.initial.is_some()
                    && s.has(INITIAL)
            },
        ),
        (
            "missing registry refuses GC without losing rescue",
            |s: &State| {
                s.gc == Gc::Refused
                    && s.service == Service::MissingRegistry
                    && s.journal.initial.is_some()
                    && s.has(INITIAL)
            },
        ),
        (
            "normal retention may collect released recovery objects",
            |s: &State| {
                s.journal.released
                    && s.parent == Parent::Complete
                    && matches!(s.gc, Gc::Swept(0, 0))
                    && s.objects == 0
            },
        ),
    ] {
        let trace = report
            .trace_where(predicate)
            .unwrap_or_else(|| panic!("missing witness: {name}"));
        println!("WITNESS pins {name}: {trace:?}");
    }
}

fn counterexample(bug: Bug, invariant: &'static str) {
    let failure = model(bug).expect_err("weakened protocol must expose a recovery obligation");
    assert_ne!(
        failure.invariant, "state-space limit exceeded",
        "{failure:?}"
    );
    assert_eq!(failure.invariant, invariant, "{failure:?}");
    assert!(!failure.trace.is_empty());
    println!(
        "COUNTEREXAMPLE pins {bug:?}: invariant={}; trace={:?}; before={:?}; after={:?}",
        failure.invariant, failure.trace, failure.before, failure.after
    );
}

#[test]
fn pins_control_gc_ignores_active_pin() {
    counterexample(Bug::IgnoreActivePin, "GC mark omits live recovery objects");
}

#[test]
fn pins_control_unavailable_registry_is_empty() {
    counterexample(
        Bug::UnavailableMeansEmpty,
        "GC mark omits live recovery objects",
    );
}

#[test]
fn pins_control_resume_before_extension_flush() {
    counterexample(
        Bug::ResumeBeforeExtensionFlush,
        "resumed effects consumed unpinned recovery objects",
    );
}

#[test]
fn pins_control_drop_prior_generation() {
    counterexample(
        Bug::DropPriorGeneration,
        "GC mark omits live recovery objects",
    );
}

#[test]
fn pins_control_flatten_retained_and_newcomer_snapshots() {
    counterexample(
        Bug::FlattenVersions,
        "distinct retained and newcomer recovery snapshots collapsed",
    );
}

#[test]
fn pins_control_release_before_parent_completion() {
    counterexample(
        Bug::ReleaseEarly,
        "nonterminal parent lost original rescue pin",
    );
}
