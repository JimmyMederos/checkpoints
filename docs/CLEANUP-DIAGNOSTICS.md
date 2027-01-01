# Why did cleanup recommend nothing?

Run a fresh Linux preview from a Git project. The dot limits inspection to
that project. Omit it to use registered projects, or the current project
when none are registered.

```sh
ckpt cleanup recommend .
ckpt cleanup recommend . --json
```

Read the first line or the JSON `completeness` field before interpreting
the list of actions.

| Live preview | Exit | Meaning |
| --- | --- | --- |
| `complete`, no actions | 0 | The scan finished and nothing met the recommendation criteria. There may be no linked worktrees, or the existing ones may need individual review. |
| `complete`, actions | 0 | Review the proposed files, worktrees and owner handoffs. |
| `incomplete`, with or without actions | 3 | A project or a worktree could not be fully inspected. The list omits unresolved work. An empty list leaves the question open. |

The existing `incomplete` boolean reports the same state. A preview never
uses a saved inventory. Separately, [cleanup status](CLEANUP-PLAN.md#reading-the-report)
reads a saved report and can exit 3 because `stale` is true, even if its
last scan completed. A blocker code beginning with `stale/` identifies a
worktree activity check. It says nothing about the age of a saved report.

## When activity is unknown

`stale/process-unreadable` means the account could not inspect processes
that might still be using a worktree. Leave those worktrees alone. If a
check saw 13 unreadable processes on each of 422 trees, the summary shows
422 affected trees and a maximum of 13 unreadable processes in one check.
The same processes can occur in many checks.

The suggested command only displays help.

```sh
ckpt ws setup-holder-scan --help
```

The optional Linux helper requires a separate administrative decision.
Diagnostics never invoke sudo, change permissions or install a timer.
When the process list itself is unavailable, check whether the current
environment provides access to `/proc`. A missing process count is unknown.

In JSON, `process_visibility` reports the following fields.

| Field | Interpretation |
| --- | --- |
| `affected_trees` | Rows with incomplete process inspection or a failed helper check, counted once each. |
| `scan_unavailable_trees` | Affected rows for which the process list could not be read. |
| `max_unreadable_processes` | Highest count observed on an affected row. `null` means no such count was available. |
| `sudo_scan` | Whether the invocation opted in via `--sudo-scan` or `CKPT_SUDO_SCAN=1`. A check can still fail or be skipped. |
| `helper_available` | `true` when the file passed the path and ownership checks, `false` when unavailable or untrusted, `null` when no unreadable-process blocker required a file check. File checks cannot establish sudo authorization. |

## What to inspect next

On an incomplete scan, `next_diagnostic_argv` holds an argument array for
the help command above or a read-only `ckpt cleanup plan` for the projects
in the preview. The plan shows individual errors and paths. It uses the
default idle window and honors an existing environment opt-in. Keep paths
private and pass the array as arguments without shell expansion.

- `project_errors` names unavailable projects and project-level errors.
  `counts.projects_with_errors` includes `counts.unavailable_projects`.
  A missing project can explain an incomplete scan with zero known trees.
- `counts.trees` counts plan rows, including registry records. Each
  unresolved row contributes once to `counts.incomplete_trees`.
  `blockers` groups reasons on unselectable rows by `code` and `trees`.
  Rows may have several reasons. Some reasons, such as recent activity,
  reflect a successful check. For stricter batch criteria and individual
  exceptions, use `ckpt cleanup review .`.
- `totals.measured`, `totals.allocated_bytes` and
  `totals.detected_output_bytes` include measured trees even when blocked.
  These figures describe current disk use. They cannot predict savings.
- `counts.trees_with_checkpoint` counts rows with a recorded checkpoint.
  The preview leaves contents unverified. Use `ckpt cleanup history .`
  for recovery receipts and [recovery options](CLEANUP-PLAN.md).

Only a nonempty proposal includes `pick` and `apply_argv`. Always get
approval for the exact [list of actions and handoffs](CLEANUP-PLAN.md#one-approval-for-recoverable-actions).
