//! Rescue-head retention: GC closes (deletes the NAME of) the oldest rescue
//! heads beyond a bound.
//!
//! Every overwrite/rewind/restore/load mints a rescue head and every head is
//! a permanent GC root, so without a bound an always-on agent fleet grows a
//! store forever. The bound is deliberately narrow:
//!
//! * only heads that carry the persisted `rescue: true` stamp are ever
//!   closed — a legacy `pre-*` head without the stamp is REPORTED as outside
//!   the bound and never touched (a name that merely looks like a rescue
//!   head is not evidence that it is one);
//! * a promoted head is a user's durable pin, the current head is where the
//!   user stands, and a head named by an in-flight restore intent is that
//!   restore's only way back: none of them is closed, and none of them
//!   counts against the limit;
//! * closing deletes the head FILE only. Every checkpoint it reached stays
//!   until no root (heads, journal snapshots inside the horizon, …) reaches
//!   it, and only then does the ordinary sweep take the bytes.
//!
//! ORDER OF EFFECTS (the reason closing runs BEFORE the mark): the overflow
//! set is planned first, each decision is made durable in the run's
//! `heads.jsonl` BEFORE any head is touched, then each head is re-checked
//! under the held authority and removed through the witnessed
//! stage-then-finish transition, with a progress row after each. Only then
//! is the reachability mark taken — from the heads that actually exist. A
//! mark taken from a hypothetical "these heads are closed" would let the
//! sweep delete bytes of a head whose close was skipped (tip moved, promoted
//! since plan), which is exactly the data-loss shape GC exists to refuse.
//! The read-only dry run does simulate the closing (see
//! `StoreReader::roots_closing`) so its "would free" numbers are honest.
//!
//! WORKSPACE RESCUES ARE A SEPARATE CLASS. `ckpt ws reclaim` stamps the head
//! that holds a reclaimed workspace's last state with `rescue: true` AND a
//! string `workspace` field (the workspace id), plus `reclaimed_at`. Those
//! heads never count against the store-wide bound above: reclaiming hundreds
//! of workspaces must not push an unexpired rescue out. Each is kept until
//! it is older than `retention.workspace_rescue_days` (default 30; age runs
//! from `reclaimed_at`, falling back to `updated_at`), then closed by the
//! same decision-first, witnessed removal as any other rescue head. A
//! workspace head without the `rescue` stamp is a live workspace's save line
//! and is never touched. Promotion, the current head and an in-flight
//! restore exempt a workspace rescue exactly as they do any other.
//!
//! THE STAMP DOES NOT SAY THAT THE TREE IS GONE: ckpt 0.1.1 set it before its last
//! look at the tree, and left it when that stopped it. So the caller, who can read
//! the registry, names the workspaces that are not reclaimed (`super::Workspaces`),
//! and no head of theirs is closed for its stamp or counted. It also names the heads
//! of worktrees that Git has had no more for long enough: they are closed. ckpt never
//! stamps those, so that an older one does not take them for rescues of 30 days.
//! What exempts a rescue exempts them too.

use checkpoint_format::error::refusal;
use checkpoint_format::heads::{assert_head_name, head_filename};
use checkpoint_format::{
    js_truthy, parse_iso_ms_utc, parse_json, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::apfs::widest_case_key;
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use checkpoint_history::heads::CurrentHead;
use checkpoint_history::reachability::validate_restore_intent_roots;
use checkpoint_history::StoreReader;

mod execute;
mod render;
#[cfg(test)]
use checkpoint_format::parse_plain_json;
pub(crate) use execute::{close, reconcile_pending};
pub(crate) use render::{lines, payload};

/// Where one run's head-closing receipts live: decision rows first, then
/// one progress row per head. Append-only within the run.
const HEADS_FILE: &str = "heads.jsonl";

/// Staged (witnessed) head removals live beside, never inside, the object
/// `removals/` directory: pending-run recovery treats every entry of
/// `removals/` as a canonical-object transition and refuses on a stranger.
const HEAD_REMOVALS_DIR: &str = "head-removals";

const INTENT_FILE: &str = "restore/restore-intent.json";

/// Why a head is planned for closing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseKind {
    /// Beyond the store-wide count bound.
    Count,
    /// A workspace rescue older than the retention age.
    Age,
    /// One that the caller lets go of.
    Expired,
}

impl CloseKind {
    fn as_str(self) -> &'static str {
        match self {
            CloseKind::Count => "count",
            CloseKind::Age => "age",
            CloseKind::Expired => "expired",
        }
    }
}

pub(crate) struct CloseCandidate {
    pub name: String,
    pub checkpoint_id: String,
    pub created_at: String,
    pub kind: CloseKind,
}

pub(crate) struct OutsideBound {
    pub name: String,
    pub reason: &'static str,
}

pub(crate) struct RescuePlan {
    pub limit: u64,
    /// The age bound for workspace rescues, in days.
    pub workspace_days: u64,
    /// Workspace rescues subject to the age bound (exempt ones are not
    /// counted here: they sit in `stamped`).
    pub workspace_stamped: usize,
    /// Of those, the ones younger than the bound, or not reclaimed, so kept.
    pub workspace_retained: usize,
    /// Every head carrying the stamp, exempt ones included.
    pub stamped: usize,
    /// Stamped heads that count against the limit.
    pub bounded: usize,
    /// Oldest first; exactly `bounded - limit` long when over the limit.
    pub close: Vec<CloseCandidate>,
    pub outside_bound: Vec<OutsideBound>,
}

impl RescuePlan {
    /// The names of the heads to close, for a mark as if they were closed.
    pub(crate) fn closing(&self) -> Vec<String> {
        self.close.iter().map(|row| row.name.clone()).collect()
    }

    /// Of the heads that the caller lets go of, close only those of a list that was
    /// in `planned` and is in `now` with the same heads.
    pub(crate) fn still_let_go(&mut self, planned: &[Vec<String>], now: &[Vec<String>]) {
        let same = now.iter().filter(|heads| planned.contains(heads));
        let same: Vec<&String> = same.flatten().collect();
        self.close
            .retain(|row| row.kind != CloseKind::Expired || same.contains(&&row.name));
    }
}

pub(crate) struct Skipped {
    pub name: String,
    pub checkpoint_id: String,
    pub reason: &'static str,
}

#[derive(Default)]
pub(crate) struct RescueOutcome {
    pub closed: Vec<(String, String)>,
    pub skipped: Vec<Skipped>,
    /// Planned heads left for a later run because this run's receipt budget
    /// was full.
    pub deferred: Vec<(String, String)>,
}

fn head_rel(name: &str) -> Result<String, CheckpointError> {
    Ok(format!("heads/{}", head_filename(name)?))
}

fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The head an in-flight restore names as its rescue, if any. An intent
/// that exists and cannot be read propagates: `roots` would refuse the same
/// store, and a plan made blind to it could close the restore's way back.
fn intent_rescue_heads(authority: &PlatformRootedDir) -> Result<Vec<String>, CheckpointError> {
    read_intent_rescue_heads(authority).map_err(|error| {
        super::cannot_assess(
            "refusing to plan a collection with an unreadable restore intent",
            "restore-intent-unreadable".to_string(),
            JsonObject::from([
                ("code", JsonValue::from(error.code)),
                ("detail", JsonValue::Object(error.detail)),
            ]),
        )
    })
}

fn read_intent_rescue_heads(authority: &PlatformRootedDir) -> Result<Vec<String>, CheckpointError> {
    // The same read limit `roots` and the restore verbs apply, so a raised
    // `CHECKPOINT_RS_BUDGET_OVERRIDES` reaches this read too.
    let budget = checkpoint_fs::budget::BudgetPolicy::from_env()?.apply(ByteBudget::RESTORE_INTENT);
    let Some(bytes) = authority.read_file_bounded(INTENT_FILE, budget)? else {
        return Ok(Vec::new());
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        refusal(
            "json/invalid-utf8",
            "input is not valid UTF-8",
            JsonObject::from([("path", JsonValue::from(INTENT_FILE))]),
        )
    })?;
    let intent = parse_json(text)?;
    validate_restore_intent_roots(&intent).map_err(|field| {
        refusal(
            "gc/cannot-assess",
            format!("cannot read restore intent root evidence from {field}"),
            JsonObject::from([("field", JsonValue::from(field))]),
        )
    })?;
    let mut heads: Vec<String> = intent
        .as_object()
        .and_then(|object| object.get("rescue_head"))
        .filter(|value| js_truthy(value))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .into_iter()
        .collect();
    // AN OPEN RESTORE ALSO NAMES THE RESCUE HEADS OF EVERY `--continue` /
    // `--abort` PASS THAT FOLLOWED: the tree as it was just before each, with
    // whatever the person changed while the restore was wedged. Closing one
    // would take away the only copy of those changes.
    let open = intent
        .as_object()
        .and_then(|object| object.get("phase"))
        .and_then(JsonValue::as_str)
        .is_none_or(|phase| phase != "complete");
    let lineage = intent
        .as_object()
        .and_then(|object| object.get("lineage"))
        .and_then(JsonValue::as_object)
        .filter(|_| open);
    if let Some(lineage) = lineage {
        // And the head it is loading, which can be a rescue head itself:
        // `--continue` refuses once that head is gone.
        let target = lineage.get("target_head").and_then(JsonValue::as_str);
        heads.extend(target.filter(|name| !name.is_empty()).map(str::to_string));
        // MUTANT:gc-drop-later-rescue-heads
        if let Some(JsonValue::Array(later)) = lineage.get("later_rescues") {
            for note in later {
                if let Some(head) = note
                    .as_object()
                    .and_then(|note| note.get("rescue_head"))
                    .and_then(JsonValue::as_str)
                {
                    heads.push(head.to_string());
                }
            }
        }
    }
    Ok(heads)
}

fn current_name(store: &StoreReader) -> Result<Option<String>, CheckpointError> {
    match store
        .heads
        .current()
        .map_err(|error| error.into_checkpoint("read the current head for rescue retention"))?
    {
        CurrentHead::Name(name) => Ok(name.as_str().map(str::to_string)),
        CurrentHead::Absent | CurrentHead::NoName => Ok(None),
    }
}

/// Whether one head file can be reached by another spelling: every macOS
/// volume (normalized names), and a `heads/` directory that folds case
/// (NTFS, Linux casefold). The same rule as `HeadStore::refuse_alias`.
pub(super) fn heads_may_alias(authority: &PlatformRootedDir) -> bool {
    cfg!(target_os = "macos") || authority.dir_name_semantics("heads").folds_boundaries()
}

/// A head stored under a filename that another spelling of its name
/// reaches. On macOS any difference counts, since APFS can also match
/// normalized and default-ignorable spellings. Elsewhere a filename counts
/// when it shares the name's widest case key: a non-ASCII filename can
/// still fold onto an ASCII head filename (Kelvin sign, long s, `ß`).
/// Other filename drift is STORE-FORMAT V10 and stays accepted.
fn filename_aliases(name: &str, filename: &str) -> bool {
    head_filename(name).is_ok_and(|expected| {
        expected != filename
            && (cfg!(target_os = "macos")
                || widest_case_key(&expected) == widest_case_key(filename))
    })
}

fn protected_heads(
    authority: &PlatformRootedDir,
    store: &StoreReader,
    may_alias: bool,
) -> Result<(Option<String>, Vec<String>), CheckpointError> {
    let current = current_name(store)?;
    let in_flight = intent_rescue_heads(authority)?;
    // An alias must be detected before closing heads. Otherwise removal
    // could turn an aliased current or restore reference into an absent
    // head before the mark has a chance to refuse it.
    // An empty current name means no current head, as reachability reads it.
    if may_alias {
        for name in current
            .iter()
            .chain(&in_flight)
            .filter(|name| !name.is_empty())
        {
            store.heads.exists(name).map_err(|error| {
                error.into_checkpoint("check a protected head for rescue retention")
            })?;
        }
    }
    Ok((current, in_flight))
}

const DAY_MS: f64 = 86_400_000.0;

/// When a workspace rescue began its retention: `reclaimed_at`, else
/// `updated_at`, else `created_at`, as epoch milliseconds. `None` when the
/// first of them present does not parse: an age that cannot be read is never
/// guessed.
fn workspace_rescue_since(object: &JsonObject) -> Option<f64> {
    ["reclaimed_at", "updated_at", "created_at"]
        .iter()
        .find_map(|key| object.get(key).and_then(JsonValue::as_str))
        .and_then(parse_iso_ms_utc)
        .map(|ms| ms as f64)
}

/// Decide which rescue heads exceed `limit` (the store-wide count bound,
/// ordinary rescues only) and which workspace rescues are older than
/// `workspace_days` at `now_ms`. Pure observation: used by the read-only dry
/// run and, inside the held lock, by the real run.
#[cfg(test)]
pub(crate) fn plan(
    authority: &PlatformRootedDir,
    store: &StoreReader,
    limit: u64,
    workspace_days: u64,
    now_ms: f64,
) -> Result<RescuePlan, CheckpointError> {
    plan_with_pins(
        authority,
        store,
        limit,
        workspace_days,
        now_ms,
        &std::collections::BTreeSet::new(),
        &super::Workspaces::default(),
    )
}

pub(crate) fn plan_with_pins(
    authority: &PlatformRootedDir,
    store: &StoreReader,
    limit: u64,
    workspace_days: u64,
    now_ms: f64,
    pinned_ids: &std::collections::BTreeSet<String>,
    workspaces: &super::Workspaces,
) -> Result<RescuePlan, CheckpointError> {
    let expired = &workspaces.expired;
    let listed = store
        .heads
        .list_with_filenames()
        .map_err(|error| error.into_checkpoint("list heads for rescue retention"))?;
    let may_alias = heads_may_alias(authority);
    let (current, in_flight) = protected_heads(authority, store, may_alias)?;
    let mut stamped = 0_usize;
    let mut workspace_stamped = 0_usize;
    let mut workspace_retained = 0_usize;
    let mut outside_bound = Vec::new();
    let mut eligible: Vec<CloseCandidate> = Vec::new();
    let mut aged: Vec<CloseCandidate> = Vec::new();
    for (filename, head) in &listed {
        let Some(object) = head.as_object() else {
            continue;
        };
        // `list` has already refused a non-string name.
        let Some(name) = object.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        if may_alias && filename_aliases(name, filename) {
            return Err(refusal(
                "head/name-alias",
                format!("head {name:?} is stored under a different filename, {filename:?}"),
                JsonObject::from([
                    ("name", JsonValue::from(name)),
                    ("file", JsonValue::from(filename.as_str())),
                ]),
            ));
        }
        let is_rescue = object.get("rescue") == Some(&JsonValue::Bool(true));
        let is_expired = expired.iter().flatten().any(|head| head == name);
        if !is_rescue && !is_expired {
            if name.starts_with("pre-") {
                outside_bound.push(OutsideBound {
                    name: name.to_string(),
                    reason: "unstamped-legacy",
                });
            }
            continue;
        }
        stamped += usize::from(!is_expired);
        if object.get("promoted").is_some_and(js_truthy)
            || current.as_deref() == Some(name)
            || in_flight.iter().any(|head| head == name)
            || object
                .get("checkpoint_id")
                .and_then(JsonValue::as_str)
                .is_some_and(|id| pinned_ids.contains(id))
        {
            continue;
        }
        if is_expired {
            let text = |key: &str| object.get(key).and_then(JsonValue::as_str);
            let id = text("checkpoint_id").filter(|id| !id.is_empty());
            let id = id.filter(|_| assert_head_name(name).is_ok());
            if let (Some(id), Some(at)) = (id, text("created_at")) {
                aged.push(CloseCandidate {
                    name: name.to_string(),
                    checkpoint_id: id.to_string(),
                    created_at: at.to_string(),
                    kind: CloseKind::Expired,
                });
            }
            continue;
        }
        let workspace = object.get("workspace").and_then(JsonValue::as_str);
        let mut not_reclaimed = workspaces.not_reclaimed.iter();
        if not_reclaimed.any(|id| id == name || Some(id.as_str()) == workspace) {
            workspace_stamped += 1;
            workspace_retained += 1;
            stamped -= 1;
            let since = workspace_rescue_since(object);
            if since.is_none_or(|since| now_ms - since > workspace_days as f64 * DAY_MS) {
                outside_bound.push(OutsideBound {
                    name: name.to_string(),
                    reason: "not-reclaimed",
                });
            }
            continue;
        }
        if workspace.is_some_and(|id| !id.is_empty()) {
            workspace_stamped += 1;
            stamped -= 1;
            // (A pinned, current or in-flight head was exempted above, the
            // same way as an ordinary rescue.)
            if assert_head_name(name).is_err() {
                outside_bound.push(OutsideBound {
                    name: name.to_string(),
                    reason: "bad-name",
                });
                continue;
            }
            let (Some(checkpoint_id), Some(created_at), Some(since)) = (
                object
                    .get("checkpoint_id")
                    .and_then(JsonValue::as_str)
                    .filter(|id| !id.is_empty()),
                object.get("created_at").and_then(JsonValue::as_str),
                workspace_rescue_since(object),
            ) else {
                outside_bound.push(OutsideBound {
                    name: name.to_string(),
                    reason: "malformed-head",
                });
                continue;
            };
            let age = now_ms - since;
            if age.is_finite() && age > workspace_days as f64 * DAY_MS {
                aged.push(CloseCandidate {
                    name: name.to_string(),
                    checkpoint_id: checkpoint_id.to_string(),
                    created_at: created_at.to_string(),
                    kind: CloseKind::Age,
                });
            } else {
                workspace_retained += 1;
            }
            continue;
        }
        if assert_head_name(name).is_err() {
            // A stamped head whose name is outside the head-name rule (for
            // example a legacy over-long rescue name > 128 chars) cannot be
            // closed by name: report it outside the bound and keep it rather
            // than wedging GC on every run.
            outside_bound.push(OutsideBound {
                name: name.to_string(),
                reason: "bad-name",
            });
            continue;
        }
        let (Some(checkpoint_id), Some(created_at)) = (
            object
                .get("checkpoint_id")
                .and_then(JsonValue::as_str)
                .filter(|id| !id.is_empty()),
            object.get("created_at").and_then(JsonValue::as_str),
        ) else {
            // A stamped head whose age or tip cannot be read has no honest
            // place in an age ordering: leave it, say so.
            outside_bound.push(OutsideBound {
                name: name.to_string(),
                reason: "malformed-head",
            });
            continue;
        };
        eligible.push(CloseCandidate {
            name: name.to_string(),
            checkpoint_id: checkpoint_id.to_string(),
            created_at: created_at.to_string(),
            kind: CloseKind::Count,
        });
    }
    let bounded = eligible.len();
    // Oldest first: created_at, then name (both UTF-16 order, the store's
    // one comparator, so the choice is the same on every platform).
    eligible.sort_by(|a, b| {
        utf16_cmp(&a.created_at, &b.created_at).then_with(|| utf16_cmp(&a.name, &b.name))
    });
    let overflow = bounded.saturating_sub(limit as usize);
    eligible.truncate(overflow);
    let is_let_go = |name: &String| {
        let mut expired = aged.iter().filter(|row| row.kind == CloseKind::Expired);
        expired.any(|row| row.name == *name)
    };
    let stays = |heads: &&Vec<String>| !heads.iter().all(is_let_go);
    let stay: Vec<&String> = expired.iter().filter(stays).flatten().collect();
    aged.retain(|row| row.kind != CloseKind::Expired || !stay.contains(&&row.name));
    aged.sort_by(|a, b| {
        utf16_cmp(&a.created_at, &b.created_at).then_with(|| utf16_cmp(&a.name, &b.name))
    });
    eligible.extend(aged);
    Ok(RescuePlan {
        limit,
        workspace_days,
        workspace_stamped,
        workspace_retained,
        stamped,
        bounded,
        close: eligible,
        outside_bound,
    })
}

#[cfg(test)]
mod tests;
