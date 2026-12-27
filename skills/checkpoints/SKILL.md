---
name: checkpoints
description: Use Checkpoints (ckpt) on Linux when the user or project requests it for a Git checkout, agent task, Cargo build, handoff, or cleanup review.
---

# Checkpoints

Run commands in the assigned checkout, even when the tool lives elsewhere.
Use the trusted `ckpt` binary the user pointed to, the one beside this
file in the downloaded package, or the installed command. Keep using that
same executable by absolute path across shell calls. Keep the user's
account and XDG state directory. No global installation or repo edits
are needed for setup.

**For setup only**, run `ckpt projects add . --json` when asked to use
Checkpoints for this repository. This works from a linked worktree and
is safe to repeat. It remembers the project in private account state.
Stop here if there is no coding task. For a read-only cleanup review,
use `ckpt cleanup plan . --json` without registering or starting a session.

## Work on a coding task in a trusted checkout

1. Before editing, run `ckpt agent start --task 'short non-sensitive summary' --json`.
   If the project is unregistered and the user authorized setup, register
   it as above and retry once. For an assigned external Cargo target
   under an approved build parent, include `--target /absolute/path` at
   start. Never claim old output just to make it eligible for cleanup.
2. Keep `session.session_id` with this job. Pass the returned `env` to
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
4. Once this job and all its writers have stopped, run `finish_argv` or
   `ckpt agent finish ID --json` with the exact saved ID. On interruption
   or uncertain ownership, leave the session active and report its ID.
   Sessions survive restarts.

Finish ends the session and any attached build claim. It does not save
files or release the workspace. Cleanup, removal and scheduled actions
require separate authorization. Never infer consent from a preview.
