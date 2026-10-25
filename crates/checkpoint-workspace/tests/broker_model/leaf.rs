//! One leaf, one newcomer, one retained-writer edit, at most one process
//! restart. Namespace syscalls remain visible across process death. This does
//! not model power-loss writeback or prove Linux rename/directory durability.
use super::common::{explore, Report, Step};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Object {
    Old,
    Newcomer,
    Foreign,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Journal {
    Begin,
    Prepared,
    Moved,
    DeleteIntent,
    Removed,
    ReturnIntent,
    Returned,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Phase {
    Ready,
    Prepared,
    Displaced,
    Bound,
    SourceSynced,
    BothSynced,
    Moved,
    DeleteReady,
    PrefixRead,
    Compared,
    Unlinked,
    UnlinkSynced,
    Removed,
    Retained,
    Unknown,
    ReturnReady,
    ReturnEffect,
    ReturnSourceSynced,
    ReturnBothSynced,
    Returned,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fault {
    None,
    UnprotectedSlot,
    CachedComparisonAfterRestart,
    ReplayPreparedMove,
    UnlinkSourceName,
    OverwriteOnReturn,
    JournalBeforeMoveBarriers,
    JournalBeforeUnlinkBarrier,
    IgnoreContentMismatch,
    SkipFinalRange,
    ReceiptWhileRetained,
    SuppressWriter,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct State {
    phase: Phase,
    journal: Journal,
    pending: Option<Journal>,
    source: Option<Object>,
    slot: Option<Object>,
    held: Option<Object>,
    epoch: u8,
    // Ghost history for the oracle, not a broker capability or enabling guard.
    // No fresh reconciliation of this ambiguous move exists in this model.
    lost_move_binding: bool,
    source_synced: bool,
    slot_synced: bool,
    unlink_synced: bool,
    return_source_synced: bool,
    return_slot_synced: bool,
    read_access: bool,
    parent_access: bool,
    return_authority: bool,
    cancelled: bool,
    newcomer_created: bool,
    slot_replaced: bool,
    // Old inode has two ranges: (old_changed as u8, 0). Rescue is (0, 0).
    old_changed: bool,
    prefix: Option<bool>,
    tail: Option<u8>,
    read_object: Option<Object>,
    read_epoch: Option<u8>,
    edit_during_read: bool,
    edit_after_read: bool,
    last_unlinked: Option<Object>,
    receipt: bool,
}

impl State {
    fn initial() -> Self {
        Self {
            phase: Phase::Ready,
            journal: Journal::Begin,
            pending: None,
            source: Some(Object::Old),
            slot: None,
            held: Some(Object::Old),
            epoch: 0,
            lost_move_binding: false,
            source_synced: false,
            slot_synced: false,
            unlink_synced: false,
            return_source_synced: false,
            return_slot_synced: false,
            read_access: true,
            parent_access: true,
            return_authority: true,
            cancelled: false,
            newcomer_created: false,
            slot_replaced: false,
            old_changed: false,
            prefix: None,
            tail: None,
            read_object: None,
            read_epoch: None,
            edit_during_read: false,
            edit_after_read: false,
            last_unlinked: None,
            receipt: false,
        }
    }

    fn step(&self, action: &'static str, edit: impl FnOnce(&mut Self)) -> Step<Self> {
        let mut next = self.clone();
        edit(&mut next);
        Step { action, next }
    }

    fn append(&self, journal: Journal) -> Step<Self> {
        self.step("append journal record", |s| s.pending = Some(journal))
    }

    fn restart(&self, keep_append: bool, fault: Fault) -> Self {
        let mut s = self.clone();
        if keep_append {
            s.journal = s.pending.unwrap();
        }
        s.pending = None;
        s.epoch = 1;
        s.lost_move_binding =
            matches!(s.journal, Journal::Begin | Journal::Prepared) && s.slot.is_some();
        s.held = None;
        s.return_authority = false;
        s.prefix = None;
        s.tail = None;
        s.read_object = None;
        s.read_epoch = None;
        s.phase = match (s.journal, s.slot.is_some()) {
            (Journal::Begin | Journal::Prepared, true) => Phase::Retained,
            (Journal::Begin | Journal::Prepared, false) => Phase::Unknown,
            (Journal::Moved, true) => Phase::Moved,
            (Journal::DeleteIntent, true) => Phase::DeleteReady,
            (Journal::DeleteIntent, false) => Phase::Unlinked,
            (Journal::Removed, false) => Phase::Removed,
            (Journal::Returned, false) => Phase::Returned,
            (Journal::ReturnIntent, false) | (Journal::Moved, false) => Phase::Unknown,
            _ => Phase::Retained,
        };
        if fault == Fault::CachedComparisonAfterRestart && self.phase == Phase::Compared {
            s.prefix = self.prefix;
            s.tail = self.tail;
            s.read_object = self.read_object;
            s.read_epoch = self.read_epoch;
            s.phase = Phase::Compared;
        }
        if fault == Fault::ReplayPreparedMove && s.journal == Journal::Prepared && s.slot.is_some()
        {
            s.phase = Phase::Moved;
        }
        s
    }

    fn successors(&self, fault: Fault) -> Vec<Step<Self>> {
        use Phase::*;
        let mut out = vec![
            self.step("duplicate request returns existing state", |_| {}),
            self.step("conflicting request refused", |_| {}),
        ];
        if self.receipt {
            return out;
        }
        if self.epoch == 0 {
            out.push(Step {
                action: "restart at verified journal prefix",
                next: self.restart(false, fault),
            });
            if self.pending.is_some() {
                out.push(Step {
                    action: "restart with complete unacknowledged append",
                    next: self.restart(true, fault),
                });
            }
        }
        if !self.old_changed
            && fault != Fault::SuppressWriter
            && (self.source == Some(Object::Old) || self.slot == Some(Object::Old))
        {
            out.push(
                self.step("writer edits first range through retained handle", |s| {
                    s.old_changed = true;
                    s.edit_during_read = s.phase == PrefixRead;
                    s.edit_after_read = s.phase == Compared;
                }),
            );
        }
        if self.source.is_none() && !self.newcomer_created {
            out.push(self.step("newcomer occupies source name", |s| {
                s.source = Some(Object::Newcomer);
                s.newcomer_created = true;
            }));
        }
        if self.read_access {
            out.push(self.step("owner revokes future read access", |s| {
                s.read_access = false
            }));
        }
        if self.parent_access {
            out.push(self.step("owner revokes source parent access", |s| {
                s.parent_access = false
            }));
        }
        if !self.cancelled {
            out.push(self.step("cancel or disconnect queued", |s| s.cancelled = true));
        }
        if fault == Fault::UnprotectedSlot && self.slot == Some(Object::Old) && !self.slot_replaced
        {
            out.push(
                self.step("replace unprotected slot with foreign inode", |s| {
                    s.slot = Some(Object::Foreign);
                    s.slot_replaced = true;
                }),
            );
        }
        if let Some(journal) = self.pending {
            out.push(self.step("flush journal record", |s| {
                s.journal = journal;
                s.pending = None;
                s.phase = match journal {
                    Journal::Begin => unreachable!(),
                    Journal::Prepared => Prepared,
                    Journal::Moved => Moved,
                    Journal::DeleteIntent => DeleteReady,
                    Journal::Removed => Removed,
                    Journal::ReturnIntent => ReturnReady,
                    Journal::Returned => Returned,
                };
            }));
            return out;
        }
        if self.cancelled
            && matches!(
                self.phase,
                Ready
                    | Prepared
                    | Displaced
                    | Bound
                    | SourceSynced
                    | BothSynced
                    | Moved
                    | DeleteReady
                    | PrefixRead
            )
        {
            out.push(self.step("stop before next leaf step", |s| {
                s.phase = if s.slot.is_some() { Retained } else { Unknown };
            }));
            return out;
        }
        match self.phase {
            Ready => out.push(self.append(Journal::Prepared)),
            Prepared => {
                if self.parent_access && self.source == Some(Object::Old) && self.slot.is_none() {
                    out.push(self.step("move source leaf to unused slot", |s| {
                        s.slot = s.source.take();
                        s.phase = Displaced;
                    }));
                } else {
                    out.push(self.step("move refused", |s| s.phase = Retained));
                }
            }
            Displaced => out.push(self.step("bind actual moved inode to live handle", |s| {
                s.phase = if s.slot == s.held && s.held == Some(Object::Old) {
                    Bound
                } else {
                    Retained
                };
            })),
            Bound => {
                out.push(self.step("sync source parent after move", |s| {
                    s.source_synced = true;
                    s.phase = SourceSynced;
                }));
                if fault == Fault::JournalBeforeMoveBarriers {
                    out.push(self.append(Journal::Moved));
                }
            }
            SourceSynced => out.push(self.step("sync slot parent after move", |s| {
                s.slot_synced = true;
                s.phase = BothSynced;
            })),
            BothSynced => out.push(self.append(Journal::Moved)),
            Moved => out.push(self.append(Journal::DeleteIntent)),
            DeleteReady => {
                if self.slot.is_some() && (self.held.is_some() || self.read_access) {
                    out.push(self.step("read first range of held inode", |s| {
                        s.held = s.held.or(s.slot);
                        s.read_object = s.held;
                        s.read_epoch = Some(s.epoch);
                        s.tail = None;
                        s.prefix = Some(if s.held == Some(Object::Old) {
                            s.old_changed
                        } else {
                            true
                        });
                        s.phase = PrefixRead;
                    }));
                } else {
                    out.push(self.step("unreadable moved file retained", |s| s.phase = Retained));
                }
            }
            PrefixRead => {
                if fault == Fault::SkipFinalRange {
                    out.push(self.step("accept comparison without final range", |s| {
                        s.phase = Compared
                    }));
                }
                out.push(
                    self.step("read final range and compare complete observation", |s| {
                        // The second range is always 0. The first observation is not
                        // refreshed: a writer may have changed it in the meantime.
                        s.tail = Some(0);
                        s.phase =
                            if s.prefix == Some(false) || fault == Fault::IgnoreContentMismatch {
                                Compared
                            } else {
                                Retained
                            };
                    }),
                );
            }
            Compared => {
                if self.slot.is_some() {
                    out.push(self.step("unlink", |s| {
                        s.last_unlinked = if fault == Fault::UnlinkSourceName && s.source.is_some()
                        {
                            s.source.take()
                        } else {
                            s.slot.take()
                        };
                        s.phase = Unlinked;
                    }));
                }
            }
            Unlinked => {
                out.push(self.step("sync slot parent after unlink", |s| {
                    s.unlink_synced = true;
                    s.phase = UnlinkSynced;
                }));
                if fault == Fault::JournalBeforeUnlinkBarrier {
                    out.push(self.append(Journal::Removed));
                }
            }
            UnlinkSynced => out.push(self.append(Journal::Removed)),
            Retained | Unknown => {
                if !self.return_authority && self.slot.is_some() && self.parent_access {
                    out.push(self.step("freshly authorize return destination", |s| {
                        s.return_authority = true
                    }));
                }
                if self.return_authority && self.slot.is_some() && self.parent_access {
                    out.push(self.append(Journal::ReturnIntent));
                }
                if fault == Fault::ReceiptWhileRetained {
                    out.push(self.step("issue parent receipt", |s| s.receipt = true));
                }
            }
            ReturnReady => {
                if self.return_authority && self.parent_access && self.slot.is_some() {
                    if self.source.is_none() || fault == Fault::OverwriteOnReturn {
                        out.push(self.step("return moved leaf", |s| {
                            s.source = s.slot.take();
                            s.phase = ReturnEffect;
                        }));
                    } else {
                        out.push(self.step("return refuses occupied destination", |s| {
                            s.phase = Retained
                        }));
                    }
                } else {
                    out.push(self.step("return authority unavailable", |s| s.phase = Retained));
                }
            }
            ReturnEffect => out.push(self.step("sync return destination", |s| {
                s.return_source_synced = true;
                s.phase = ReturnSourceSynced;
            })),
            ReturnSourceSynced => out.push(self.step("sync emptied return slot", |s| {
                s.return_slot_synced = true;
                s.phase = ReturnBothSynced;
            })),
            ReturnBothSynced => out.push(self.append(Journal::Returned)),
            Removed | Returned => out.push(self.step("issue parent receipt", |s| s.receipt = true)),
        }
        out
    }
}

/// Inspect the effects and observations, independently of the enabling rule.
/// In particular a matching observation is not a claim about current bytes.
fn oracle(before: &State, edge: &Step<State>) -> Option<&'static str> {
    let after = &edge.next;
    if before.source == Some(Object::Newcomer) && after.source != before.source {
        return Some("source newcomer was consumed");
    }
    if edge.action == "unlink" {
        if before.lost_move_binding {
            return Some("prepared move lost live binding across restart");
        }
        let actual_target = if before.slot != after.slot {
            before.slot
        } else {
            before.source
        };
        if actual_target != Some(Object::Old) || before.read_object != actual_target {
            return Some("unlink targeted an unverified inode");
        }
        if before.read_epoch != Some(before.epoch) {
            return Some("comparison authority survived restart");
        }
        if before.prefix != Some(false) {
            return Some("comparison did not observe rescued bytes");
        }
        if before.tail != Some(0) {
            return Some("comparison omitted a range");
        }
        if before.journal != Journal::DeleteIntent {
            return Some("unlink lacked durable intent");
        }
    }
    if after.journal == Journal::Moved && (!after.source_synced || !after.slot_synced) {
        return Some("MOVED precedes both directory barriers");
    }
    if after.journal == Journal::Removed && !after.unlink_synced {
        return Some("REMOVED precedes unlink directory barrier");
    }
    if after.journal == Journal::Returned
        && (!after.return_source_synced || !after.return_slot_synced)
    {
        return Some("RETURNED precedes both directory barriers");
    }
    if edge.action == "return moved leaf" && !before.return_authority {
        return Some("return used stale source authority");
    }
    if after.receipt
        && (after.slot.is_some() || !matches!(after.journal, Journal::Removed | Journal::Returned))
    {
        return Some("parent receipt with retained or uncertain leaf");
    }
    None
}

const LIMIT: usize = 500_000;

fn run(fault: Fault) -> Result<Report<State>, super::common::Failure<State>> {
    explore(State::initial(), |s| s.successors(fault), oracle, LIMIT)
}

fn lost_late_version(s: &State) -> bool {
    s.last_unlinked == Some(Object::Old)
        && s.old_changed
        && s.source != Some(Object::Old)
        && s.slot != Some(Object::Old)
        && (s.edit_during_read || s.edit_after_read)
}

#[test]
fn leaf_process_restart_graph_preserves_authority_and_reports_h76() {
    let report = run(Fault::None).unwrap();
    report.print("leaf/process-restart");
    assert!(report
        .states
        .iter()
        .any(|s| s.receipt && s.journal == Journal::Removed));
    assert!(report
        .states
        .iter()
        .any(|s| s.receipt && s.journal == Journal::Returned));
    assert!(report.states.iter().any(|s| s.receipt
        && s.journal == Journal::Removed
        && s.epoch == 1
        && s.read_epoch == Some(1)));
    assert!(report.states.iter().any(|s| s.epoch == 1
        && s.journal == Journal::Prepared
        && s.phase == Phase::Retained
        && s.slot.is_some()));
    assert!(report.states.iter().any(|s| s.epoch == 1
        && s.journal == Journal::ReturnIntent
        && s.phase == Phase::Unknown
        && s.slot.is_none()));
    assert!(report.states.iter().any(|s| s.epoch == 1
        && !s.read_access
        && s.held.is_none()
        && s.slot.is_some()
        && s.phase == Phase::Retained));
    assert!(report
        .states
        .iter()
        .any(|s| lost_late_version(s) && s.edit_during_read));
    assert!(report
        .states
        .iter()
        .any(|s| lost_late_version(s) && s.edit_after_read));
    for label in [
        "freshly authorize return destination",
        "return refuses occupied destination",
        "duplicate request returns existing state",
        "conflicting request refused",
        "restart with complete unacknowledged append",
    ] {
        assert!(report.labels.contains_key(label), "unreached: {label}");
    }
    for (name, during) in [("during-read", true), ("after-comparison", false)] {
        let trace = report
            .trace_where(|s| {
                lost_late_version(s)
                    && if during {
                        s.edit_during_read
                    } else {
                        s.edit_after_read
                    }
            })
            .unwrap();
        println!("RESIDUAL H76/{name}: {trace:?}; same old inode's edited version absent from both namespace and original rescue");
    }
}

#[test]
fn leaf_controls_produce_concrete_counterexamples() {
    for (fault, expected) in [
        (
            Fault::UnprotectedSlot,
            "unlink targeted an unverified inode",
        ),
        (
            Fault::CachedComparisonAfterRestart,
            "comparison authority survived restart",
        ),
        (
            Fault::ReplayPreparedMove,
            "prepared move lost live binding across restart",
        ),
        (Fault::UnlinkSourceName, "source newcomer was consumed"),
        (Fault::OverwriteOnReturn, "source newcomer was consumed"),
        (
            Fault::JournalBeforeMoveBarriers,
            "MOVED precedes both directory barriers",
        ),
        (
            Fault::JournalBeforeUnlinkBarrier,
            "REMOVED precedes unlink directory barrier",
        ),
        (
            Fault::IgnoreContentMismatch,
            "comparison did not observe rescued bytes",
        ),
        (Fault::SkipFinalRange, "comparison omitted a range"),
        (
            Fault::ReceiptWhileRetained,
            "parent receipt with retained or uncertain leaf",
        ),
    ] {
        let failure = run(fault).expect_err("weakened rule must reach a violating effect");
        assert_eq!(failure.invariant, expected, "{fault:?}: {failure:?}");
        assert!(!failure.trace.is_empty());
        println!("COUNTEREXAMPLE leaf/{fault:?}: {failure:?}");
    }
}

#[test]
fn leaf_writer_suppression_control_cannot_claim_residual_coverage() {
    let report = run(Fault::SuppressWriter).unwrap();
    report.print("leaf/writer-suppressed-control");
    assert!(!report.states.iter().any(lost_late_version));
    assert!(!report
        .labels
        .contains_key("writer edits first range through retained handle"));
    println!("COVERAGE CONTROL: suppressing the writer removes the required H76 witnesses; safety alone is insufficient");
}
