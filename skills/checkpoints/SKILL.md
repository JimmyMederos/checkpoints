---
name: checkpoints
description: Use Checkpoints (ckpt) on Linux when the user or project requests it for a Git checkout, agent task, Cargo build, handoff, or cleanup review.
---

# Checkpoints

Run commands in the assigned checkout, even when the tool lives elsewhere.
Use the trusted `ckpt` binary the user pointed to, the one beside this
file in the downloaded package, or the installed command. Keep using that
same executable by absolute path across shell calls. A trusted wrapper
also provides its path in `CKPT_AGENT_BIN`. Keep the user's
account and XDG state directory. No global installation or repo edits
are needed for setup.

**For setup only**, run `ckpt projects add . --json` when asked to use
Checkpoints for this repository. This works from a linked worktree and
is safe to repeat. It remembers the project in private account state.
Stop here if there is no coding task. For a read-only cleanup review,
use `ckpt cleanup plan . --json` without registering or starting a session.

## Work on a coding task in a trusted checkout

1. If `CKPT_AGENT_SESSION` is set, run `ckpt agent status --json`. Check
   that the session is active and belongs to this job and checkout.
   Stop and report any mismatch. Reuse the session and its Cargo target.
   With `runner_active`, leave finish to the runner. Never launch a second
   session or pass this job's environment into an unrelated checkout.
   The session itself saves no files. If `CKPT_AGENT_RECORDING` is set
   by the trusted wrapper, avoid nested recording and leave that action
   to the wrapper. Check the final receipt after the command stops.
2. Otherwise run `ckpt agent start --task 'short non-sensitive summary' --json`
   before editing. Include `--register` if the user authorized project
   setup. Keep any assigned Cargo environment. An approved target or
   project default is picked up automatically. When asked to allocate a
   private Cargo target, include `--allocate` at start. This overrides
   inherited Cargo paths for the job. Use `--target /absolute/path` for
   an explicit assignment instead. Check `session.target`, then use the
   returned `CARGO_TARGET_DIR` across shell calls. Never share it with
   another checkout or claim old output to make it eligible for cleanup.
   Keep `session.session_id` with this job. Pass the returned `env` to
   child processes, including Cargo. Run returned argv arrays as separate
   arguments, never as shell text. If a session already exists, resume
   only with this job's known ID and a matching active checkout. Never
   take over another job or finish it to clear a conflict.
3. Before handoff, run `status_argv` or `ckpt agent status ID --json`.
   Run `review_argv` to see staged, unstaged, untracked and ignored
   paths. The `git.hidden` count covers tracked paths Git was told to
   skip. Ignored files such as `.env` can exist even when it is zero.
   Check local commits and Git operations. Report outstanding work,
   missing evidence and test results without exposing file contents.
   When available, run `handoff_argv` for the workspace identity, claim
   state and actions tied to this job. Report any incomplete evidence.
   Never treat the linked count as proof all changes are saved.
4. Only finish a session you started manually. Once this job and all
   writers have stopped, run `finish_argv` or `ckpt agent finish ID --json`
   with the exact saved ID. Leave wrapped jobs to the runner. On interruption
   or uncertain ownership, leave the session active and report its ID.
   Sessions survive restarts. In the finish or runner receipt, check
   `incomplete`, `cleanup_review.outstanding`, `actions.pending` and
   `actions.before_only` when present. Report local work and the relevant
   action IDs. Never claim authorship of preexisting edits or share the
   full receipt. `cleanup_review.state` never approves cleanup.

Finish ends the session and any attached build claim. It does not save
files or release the workspace. Cleanup, removal and scheduled actions
require separate authorization. Never infer consent from a preview.

For cleanup questions use `ckpt cleanup review . --json` for local paths,
exclusive commits and the proposed batch. Check `incomplete` and the
exceptions before drawing conclusions. Use `ckpt cleanup space --json`
for per-device estimates across registered projects. Distinguish the
batch from all selectable trees and immediate cost from later savings.
Keep paths and file contents private. A proposal never grants consent.

When available, `ckpt cleanup recommend --json` previews recoverable
actions together. Show the owner each quarantine, artifact path and
handoff. Explain which originals will move and where copies will live.
If supported, use `--drive PATH --estimate` to check both devices and
`--only ID,ID` to preview a smaller list. Use the new approval arguments.
Report unknown costs, delayed savings and incomplete process visibility.
Wait for explicit approval before using `apply_argv`. If the list changes,
review again. Report outcomes and recovery commands even on partial failure.
Purge requires separate approval. Always retain the selected `--pick` IDs.


## Optional working-file recovery on Linux

Use this only when the user opts into action capture and `ckpt help action`
is available. Run `ckpt action preview --json` first. Check the actual paths,
including ignored files and private data. Saves are local and unencrypted.
Do not edit exclusions, install hooks or enable automatic capture on your own.

- When asked to launch a trusted job with recording from outside a session,
  review `ckpt action preview --json` at the checkout root. Then use
  `ckpt agent run --record --json -- PROGRAM ARGS...`. Check the child
  status, `recorded_action`, `action_capture` and `release_pending`.
  Resolve pending actions with their owner before ending a reservation.
- For a trusted foreground command inside a plain session, use
  `ckpt action run --json -- PROGRAM ARGS...`.
  Child output goes to stderr. Check the child status and the receipt's
  `state`. Keep the action ID and project path for handoff.
- For a single editor call, pair `ckpt action start --path FILE --json` with
  `ckpt action finish ID --json` after the call has stopped. Skip manual
  pairing if a wrapper or hook already records this action. Leave any
  unexpected pending action for its owner.
- With permission, use `ckpt agent handoff ID --path FILE --json` to check
  a checkout-relative file in the latest linked action's before save.
  Only `file_coverage.state` of `verified` confirms the saved file's bytes.
  `excluded`, `absent` and `unrecorded` leave other sources unexamined.
- Use `ckpt find NAME --json` to locate an earlier file. Check the scope
  and incomplete flag. With permission to inspect potentially sensitive
  contents, use `--pick ID` from `matches[].pick` and optionally
  `--against ID` for a second version. With separate recovery permission,
  use `--pick ID --into NEW_DIRECTORY` for one file. The original
  `recovery_argv` copies the entire save.
- Review `ckpt action history --json` and `ckpt action diff ID --json`.
  Other people can have edited the same files in the same interval.
  Prefer `ckpt action recover ID before --into NEW_DIRECTORY` for inspection.
  Never automatically approve ready paths. Show exact changes and wait
  for the user's selection before applying an undo or redo.
  Preview the selected paths again with `--json -- PATHS...`. If
  `requires_confirm_unusual` is true, show `unusual_reason` and get
  explicit approval for those removals before adding `--confirm-unusual`.
