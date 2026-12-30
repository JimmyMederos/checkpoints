//! Local history and supplied PR reports can guide review. Neither the
//! quarantine proposal nor the IDs in it depend on this classification.
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Groups(BTreeMap<&'static str, (&'static str, u64, u64)>);

impl Groups {
    pub(super) fn add(
        &mut self,
        row: &Row,
        history: Option<&comparison::Comparison>,
        diff: Option<&comparison::Difference>,
        incomplete: bool,
        lines: &mut Vec<String>,
    ) -> Value {
        let head = row.head.as_deref();
        let primary = row
            .facts
            .as_ref()
            .filter(|f| head == Some(f.observed_head.as_str()))
            .and_then(|f| f.merged);
        let fork = diff.and_then(|d| d.fork.as_deref());
        let default = history
            .filter(|h| h.default.is_some())
            .and(fork)
            .zip(head)
            .map(|(id, tip)| id == tip);
        let snapshots = history.map(|h| &h.snapshots);
        let main_commit = snapshots.and_then(|s| s.get(head?)?.2);
        let default_commit = snapshots.and_then(|s| s.default_branch(head?)?.matching_commit);
        let paths = diff.and_then(|d| d.changed_paths_match_tip);
        let reported = |state: &str| row.signals.pulls.iter().any(|(_, s)| s == state);
        let (group, detail) = if reported("OPEN") {
            ("open_pr", "Open PR reported. Check with the owner")
        } else if primary == Some(true) {
            (
                "primary_ancestor",
                "Commit in primary history. Check local work",
            )
        } else if default == Some(true) {
            (
                "default_ancestor",
                "Commit in local default history. Check the primary branch",
            )
        } else if main_commit.is_some() || default_commit.is_some() {
            (
                "matching_snapshot",
                "Same committed tree. Verify the integration commit",
            )
        } else if paths == Some(true) {
            (
                "matching_paths",
                "Branch changes match the comparison tip. Check for a squash",
            )
        } else if reported("MERGED") {
            (
                "reported_merged",
                "Merged PR reported. Check its target and later edits",
            )
        } else if incomplete {
            ("unknown", "Incomplete evidence. Inspect this checkout")
        } else {
            (
                "unconfirmed",
                "No integration observed. Review branch changes",
            )
        };
        let (_, n, size) = self.0.entry(group).or_insert((detail, 0, 0));
        *n += 1;
        *size = size.saturating_add(row.allocated());
        lines.push(format!("    {detail}"));
        for (number, state) in &row.signals.pulls {
            lines.push(format!("    Reported PR #{number}  ·  {state}"));
        }
        JsonObject::from([
            ("group", group.into()),
            ("primary_ancestor", primary.map_or(Value::Null, Value::from)),
            ("default_ancestor", default.map_or(Value::Null, Value::from)),
            ("fork", fork.map_or(Value::Null, Value::from)),
            (
                "matching_primary_commit",
                main_commit.map_or(Value::Null, Value::from),
            ),
            (
                "matching_default_commit",
                default_commit.map_or(Value::Null, Value::from),
            ),
            (
                "changed_paths_match_tip",
                paths.map_or(Value::Null, Value::from),
            ),
        ])
        .into()
    }

    pub(super) fn render(self, lines: &mut Vec<String>) -> Value {
        if !self.0.is_empty() {
            lines.push("Integration clues only  ·  Local refs may be stale. Always check blockers and local work.".into());
        }
        let mut groups = JsonObject::new();
        for (key, (detail, n, size)) in self.0 {
            lines.push(format!("  {n:>5}  {detail}"));
            groups.set(
                key,
                JsonObject::from([
                    ("worktrees", number(n)),
                    ("allocated_bytes", number(size)),
                    ("guidance", detail.into()),
                ])
                .into(),
            );
        }
        groups.into()
    }
}
