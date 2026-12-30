# Review branch integration on Linux

Run `ckpt cleanup review` to distinguish work already in the primary
checkout from work that only appears in the project's local default-branch
history. Use `--json` to inspect the evidence for each worktree. This reads
local Git objects and refs. It never contacts a remote or fetches missing
history. Remote-tracking refs may be stale.

If the primary checkout is on a feature branch, check
`projects[].default_branch` and `primary_vs_default`. For instance, 3 ahead
and 12 behind means the primary tip has three commits absent from the
local default tip and lacks twelve commits reachable from that tip. Verify
the intended merge target with the owner. A missing symbolic `origin/HEAD`
leaves the default fields null. Ahead and behind are also null when the
comparison fails or exceeds 65,536 commits.

## Reading integration groups

`integration_groups` counts worktrees and measured allocation by the first
applicable clue below. A group includes blocked rows. Its bytes describe the
observed trees and do not predict savings. Unfinished cleanup records stay
in history review, outside these groups.

| `worktrees[].integration.group` | What to check |
| --- | --- |
| `open_pr` | An open PR in supplied context takes priority. Coordinate with the owner. |
| `primary_ancestor` | The primary history contains this commit. Check local changes and exclusions. |
| `default_ancestor` | The local default history contains this commit. Check the primary checkout's branch. |
| `matching_snapshot` | Identical committed files appeared in recent primary or default history. Check the matching commit and any later edits. |
| `matching_paths` | All paths in a nonempty branch delta agree with the comparison tip. Look for a squash or cherry-pick. |
| `reported_merged` | The supplied PR report says merged. Verify the target and subsequent changes. |
| `unknown` | Evidence was incomplete. Inspect the worktree before proceeding. |
| `unconfirmed` | No integration clue was found. Review the branch changes and exclusive commits. |

The same content can appear independently. Even a confirmed ancestor can
have been reverted. Review `verdict`, `blockers`, `incomplete`, local changes and
the actual proposal separately. These observations never add selections, grant
handoff or authorize removal.

## Evidence behind the group

- `primary_ancestor` and `default_ancestor` record ancestry. A null result
  means the check was unavailable. `matching_primary_commit` and
  `matching_default_commit` name exact tree matches among the most recent
  2,048 first-parent commits on each tip. A missing match proves nothing.
- `fork` is the unique merge base with the local default tip, falling back to
  the primary tip when no default exists. `changed_paths_match_tip` compares
  all committed changes since that fork against the same tip, including
  deletions and mode changes. Unrelated changes elsewhere are allowed. The
  result is null if there are no changed paths, the comparison is unavailable,
  or the list exceeds 128 names or 32 KiB. Partial lists never qualify.
- `pull_requests` on each worktree lists only supplied reports matching its
  branch and commit. See [context format](CLEANUP-PLAN.md#agent-and-pull-request-context).
  A closed PR alone provides no merge evidence.
