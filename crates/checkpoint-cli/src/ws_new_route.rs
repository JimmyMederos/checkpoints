//! Which route `ckpt ws new` takes: a fresh tree, or a released workspace's
//! tree recycled in place, and how the output says so (`route`).
//!
//! Without a route flag ckpt chooses ([`Asked::Auto`]): it looks for a
//! released workspace of the project (the registry's records, nothing
//! else) and, only when there is one, plans a recycle as `--recycle` does,
//! taking a tree only when the estimate of `checkpoint_workspace::recycle::cost`
//! says the recycle pays off. Nothing on that route refuses: whatever stops
//! the recycle (a tree in use, processes the holder scan cannot inspect, a
//! plan that fails, an execution that stops before it changed anything)
//! makes a fresh tree, and the output says why. `--recycle` and
//! `--recycle-from` keep their meaning; `--fresh`, `--path` and macOS take
//! a fresh tree without looking.

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_workspace::recycle::{self, cost};

use crate::args::ParsedArgs;
use crate::ws_sudo_scan::Need;

/// What the command line asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// A fresh tree, for this reason (a flag, or the platform).
    Fresh { why: &'static str, by_flag: bool },
    /// `--recycle` or `--recycle-from`.
    Recycle,
    /// No route flag: ckpt chooses.
    Auto,
}

impl Asked {
    pub(crate) fn of(parsed: &ParsedArgs, recycle: bool) -> Asked {
        if recycle {
            Asked::Recycle
        } else if parsed.flag_bool("fresh") {
            Asked::Fresh {
                why: "--fresh asks for one",
                by_flag: true,
            }
        } else if parsed.flag("path").is_some() {
            Asked::Fresh {
                why: "--path puts the tree there, and a recycled tree stays where it is",
                by_flag: true,
            }
        } else if cfg!(target_os = "macos") {
            Asked::Fresh {
                why: "recycling a released workspace is not available on macOS yet",
                by_flag: false,
            }
        } else {
            Asked::Auto
        }
    }
}

/// The route taken, for the output.
pub(crate) struct Route {
    pub(crate) recycled: bool,
    /// ckpt chose it (else a flag did).
    pub(crate) by_ckpt: bool,
    pub(crate) reason: String,
    /// The estimate of the tree taken (automatic route only).
    pub(crate) estimate: Option<cost::Estimate>,
    pub(crate) considered: Vec<recycle::Considered>,
    /// Commands that would let a recycle go ahead (see [`next_steps`]).
    pub(crate) next: Vec<String>,
    /// An explicit `--recycle` that found nothing: the output keeps its
    /// `recycle: {fallback, ...}` document and line.
    pub(crate) fallback: bool,
}

impl Route {
    pub(crate) fn fresh(reason: impl Into<String>, by_ckpt: bool) -> Route {
        Route {
            recycled: false,
            by_ckpt,
            reason: reason.into(),
            estimate: None,
            considered: Vec::new(),
            next: Vec::new(),
            fallback: false,
        }
    }

    pub(crate) fn of_asked(asked: Asked) -> Option<Route> {
        match asked {
            Asked::Fresh { why, by_flag } => Some(Route::fresh(why, !by_flag)),
            _ => None,
        }
    }

    /// A recycle planned: by the automatic route (its estimate says why) or
    /// by `--recycle` / `--recycle-from` (`named`).
    pub(crate) fn recycled(plan: &recycle::RecyclePlan, asked: Asked, named: bool) -> Route {
        let reason = match &plan.estimate {
            Some(e) => format!("{} is taken: {}", plan.old.name, e.describe()),
            None if named => format!("--recycle-from names {}", plan.old.name),
            None => format!(
                "--recycle takes {}, the released tree that differs least",
                plan.old.name
            ),
        };
        Route {
            recycled: true,
            by_ckpt: asked == Asked::Auto,
            reason,
            estimate: plan.estimate.clone(),
            considered: plan.considered.clone(),
            next: Vec::new(),
            fallback: false,
        }
    }

    /// Released trees were there and none was taken for a reason other
    /// than the estimate: their build output is not reused.
    fn warm_build_lost(&self) -> bool {
        !self.recycled && self.considered.iter().any(|c| !c.passed_over())
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            (
                "taken",
                JsonValue::from(if self.recycled { "recycled" } else { "fresh" }),
            ),
            (
                "by",
                JsonValue::from(if self.by_ckpt { "ckpt" } else { "flag" }),
            ),
            ("reason", JsonValue::from(self.reason.as_str())),
            (
                "estimate",
                self.estimate
                    .as_ref()
                    .map_or(JsonValue::Null, cost::Estimate::to_json),
            ),
            ("warm_build_lost", JsonValue::Bool(self.warm_build_lost())),
            ("considered", recycle::considered_json(&self.considered)),
            ("next", crate::ws_sudo_scan::strings_json(&self.next)),
        ]))
    }

    /// `route` in the document, and a line saying which and why. An
    /// explicit `--recycle` that made a fresh workspace keeps its `recycle:
    /// {fallback, warm_build_lost, reason, next, considered}` document and
    /// its `recycle` line.
    pub(crate) fn add_to(&self, doc: &mut JsonValue, lines: &mut Vec<String>) {
        if let JsonValue::Object(o) = doc {
            o.set("route", self.to_json());
            if self.fallback {
                o.set(
                    "recycle",
                    JsonValue::Object(JsonObject::from([
                        ("fallback", JsonValue::Bool(true)),
                        ("warm_build_lost", JsonValue::Bool(self.warm_build_lost())),
                        ("reason", JsonValue::from(self.reason.as_str())),
                        ("next", crate::ws_sudo_scan::strings_json(&self.next)),
                        ("considered", recycle::considered_json(&self.considered)),
                    ])),
                );
            }
        }
        let reason = &self.reason;
        let text = if self.recycled {
            format!("recycled{}: {reason}", by(self.by_ckpt))
        } else if self.warm_build_lost() {
            format!(
                "NOT recycled{}: a fresh workspace instead, so the warm build (the build \
                 output in a released tree) is lost. {reason}",
                by(self.by_ckpt)
            )
        } else if self.fallback {
            format!("nothing recycled, so a fresh workspace instead: {reason}")
        } else {
            format!("fresh{}: {reason}", by(self.by_ckpt))
        };
        lines.push(row(if self.fallback { "recycle" } else { "route" }, text));
        for command in &self.next {
            lines.push(row("", format!("run: {command}")));
        }
    }
}

fn by(by_ckpt: bool) -> &'static str {
    if by_ckpt {
        ", ckpt's choice"
    } else {
        ""
    }
}

pub(crate) fn row(label: &str, text: String) -> String {
    format!("  {label:<8} {text}")
}

/// What to run so that a recycle refused only for processes the holder
/// scan could not inspect goes ahead. `same_command`: no workspace was
/// made, so this very command line, plus `--sudo-scan`, is the one to run;
/// otherwise the name is taken now and the next recycle needs a new one.
pub(crate) fn next_steps(
    parsed: &ParsedArgs,
    considered: &[recycle::Considered],
    sudo_scan: bool,
    same_command: bool,
) -> Vec<String> {
    let blocked = considered.iter().any(recycle::Considered::needs_sudo_scan);
    crate::ws_sudo_scan::next_steps(
        &parsed.argv,
        Need::of(blocked, sudo_scan),
        (!same_command).then_some("ckpt ws new <next-name> --recycle --sudo-scan"),
    )
}

/// A refusal of a recycle's plan or `--continue` that processes the holder
/// scan could not inspect caused (`--recycle-from`'s `ws/cannot-tell`)
/// gets `next` in its details. Nothing was made, so this command line, with
/// `--sudo-scan`, is the one to run again.
pub(crate) fn with_next(
    parsed: &ParsedArgs,
    sudo_scan: bool,
    mut err: checkpoint_format::CheckpointError,
) -> checkpoint_format::CheckpointError {
    let seen = !checkpoint_workspace::activity::uninspectable_of(&err.detail).is_empty();
    let next = crate::ws_sudo_scan::next_steps(&parsed.argv, Need::of(seen, sudo_scan), None);
    if !next.is_empty() {
        err.detail
            .set("next", crate::ws_sudo_scan::strings_json(&next));
    }
    err
}
