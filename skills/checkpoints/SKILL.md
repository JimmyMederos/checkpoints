---
name: checkpoints
description: Coordinate Linux Git worktrees and optional external Cargo targets using Checkpoints. Use for ckpt agent session setup, handoff, recovery, or cleanup review in projects using Checkpoints.
---

# Checkpoints agent workflow

Use the checkout assigned to this job. Run `ckpt projects list --json` to
verify registration if needed. Register a project only when authorized.
Keep the owner's Linux account and XDG state directory consistent.

1. Before editing, run `ckpt agent start --task 'short task' --json` in
   the checkout. Add `--agent NAME` for identification. Add `--target DIR`
   only for an assigned, existing Cargo target under a registered build
   parent. Use a short, non-sensitive label. A refusal means stop and
   inspect `ckpt agent list --json` before using the checkout.
2. Retain the successful response's `session.session_id` with this job.
   Pass the returned `env` entries to this job's child processes. The CLI
   cannot update its parent environment. Avoid a second claim on the same
   target. For an interrupted task, reconcile the ID, checkout and owner
   before resuming. A matching path alone is insufficient.
3. Before handoff, run `ckpt agent status ID --json`. Review local commits,
   staged or untracked changes, ignored files and ongoing Git operations.
   Missing Git evidence means the state is unknown. Preserve wanted work
   within the user's instructions. Report the checkout, outstanding edits,
   test results and any work another agent must continue.
4. Once this job is done and all its writers have stopped, run
   `ckpt agent finish ID --json` using the exact saved ID. If ownership
   or background activity is uncertain, leave the session active and
   report its ID to the owner. Sessions survive restarts.

Finishing releases only this session and its attached build claim.
Workspace release and cleanup require separate decisions. For a requested
cleanup review, run `ckpt cleanup plan --json` and surface exclusions,
blockers and recovery options. Obtain the user's confirmation for the
specific removals before applying a fresh plan.
