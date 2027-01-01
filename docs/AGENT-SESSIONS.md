# Agent sessions on Linux

Use a session when an agent will work in an existing Git checkout across
several commands. A session marks the checkout as in use for Checkpoints
cleanup, including when no editor or build process is running. It can
also reserve one external Cargo target. A session survives a reboot and
has no timeout.

## Point an agent at a download

Extract the Linux archive in a trusted location accessible to the
agent. The file `SKILL.md` sits next to `ckpt`. Give the agent its
absolute path and a task. For example, if you extracted to
`/home/me/tools/checkpoints`, send this message.

> Use Checkpoints for this repo. Follow `/home/me/tools/checkpoints/SKILL.md`.
> Fix the failing parser test and report what you changed.

For a binary already on PATH, use this shorter instruction.

> Use Checkpoints for this repo. Run `ckpt agent` and follow the printed guide before editing.

Use the same line in project instructions if you want it to persist
across tasks. This works with an agent that can read files and run local
commands. The guide relies on the agent following instructions. To
manage the session independently, wrap the foreground command below.
A setup-only request registers the project and leaves no session running.
Registration puts the project in the account catalog, so any existing
inventory timer includes it on the next scan.

## Launch an agent or a build

Run the downloaded binary from a trusted checkout. Use the same version
for all jobs and timers sharing the [account catalog](AGENT-BUILDS.md#upgrading-the-account-catalog).

```sh
/path/to/ckpt agent run --register -- codex
/path/to/ckpt agent run --task 'Test parser' -- cargo test --locked
```

For an isolated external Cargo target add `--allocate` before `--`.
This works with both `run` and `start`. See [build allocation](AGENT-BUILDS.md)
for default drives, environment precedence and reuse limits.

Replace everything after `--` with the command and arguments you normally
run. The command inherits the terminal and working directory. If you
give a checkout or subdirectory before `--`, the command starts there.
No shell is added. Checkpoints stores your task label, defaulting to
`Wrapped command`, and leaves command arguments out of its catalog.

Both `run` and `start` accept `--register` to remember the project once.
It is safe to repeat. Registration persists even if a later step fails.
A failed launch rolls back the session and claim. The child receives
`CKPT_AGENT_SESSION`, the runner path in `CKPT_AGENT_BIN` when available,
and any [coordinated Cargo target](AGENT-BUILDS.md). Inside the job,
`"$CKPT_AGENT_BIN" agent status --json` reports `runner_active`.
Manual finish is refused while the runner owns the session.

A normal exit, even a test failure, closes the session and its claim
when any requested final recording also succeeds.
A signal, surviving descendant, changed directory identity or uncertain
exit leaves them active. Inspect the session before finishing by ID.
Killing only the wrapper can leave the child running. Work handed to a
separate service can outlive the process tree. Use manual sessions for
jobs whose writers are managed outside that tree.

Pass `--json` before `--` for one receipt on stdout. Both child streams
then go to stderr. Check `exit_code`, `release_pending` and `pending_reason`.
Once it observes the child's exit, the runner returns the child's code
or 128 plus its signal number, even if the catalog cannot confirm release.
In that case `release_pending` is true and `session` shows the last known
state. Check `ckpt agent status SESSION_ID` before finishing manually.
A zero exit alone does not imply release. If the runner cannot write its
JSON receipt, it can report an output error instead of the child's code.
Check the session and any recorded action before retrying the job.

On a terminal, the runner prints a short handoff on stderr after the job.
Redirected streams get no extra summary. Use `--json` for automation. The
receipt includes the handoff fields described below. An incomplete read
does not change the command's exit code or undo a completed finish.

## Choose whether to record files before editing

By default, the session only reserves the checkout. A job can delete an
untracked note and finish with a clean Git status. That gives no way to
recover the note unless another tool or an earlier save captured it.

For a trusted foreground command, review the included and excluded paths
from the checkout root first. Then opt into a single [action](ACTIONS.md)
around the entire job if the coverage is right.

```sh
ckpt action preview --json
ckpt agent run --register --record --json -- python3 refactor.py
ckpt agent handoff ID --path notes.md --json
```

Replace `ID` with the run receipt's `session.session_id`. In a separate
hook integration, use the `capture_preview_argv` from start or active status
and request individual actions explicitly. The preview is a live observation.
Check that writers have stopped and no policy has changed before recording.

- The command keeps the requested working directory, while capture covers
  the **checkout root**. The rules also apply to untracked files. Git metadata,
  the index and common private names such as `.env` are excluded. Other
  sensitive or Git-ignored files can be included. The private store is local,
  unencrypted and retained after the session. One action does not capture
  intermediate versions or changes outside the checkout.
- The child starts only after the initial save and its receipt are durable.
  The child receives `CKPT_AGENT_RECORDING` with that action ID. Disable
  automatic action hooks for this job. The wrapper owns the action lock, so
  nested recordings and history inspection may be unavailable until exit.
  An unsuccessful spawn rolls back the reservation and retains the before
  save with an abandoned action.
- `recorded_action` is the wrapper's action ID or null for a plain run.
  The runner preserves child status even if the last save fails. Check
  `release_pending`, `pending_reason`, `action_capture` and `incomplete`. On
  an unconfirmed final save the reservation stays active. Stop all writers,
  inspect `ckpt action history` from the checkout root and follow the
  [interruption guidance](ACTIONS.md) before finishing the session.

### Verify one earlier file

`handoff --path` looks in the **before save of the most recent linked
action**. Use an exact checkout-relative file path without an initial
`--` or `..` components. The check uses the
captured manifest, including the exclusions at save time. It never prints
contents and leaves the working tree and Git index untouched.

| `file_coverage.state` | Meaning |
| --- | --- |
| `verified` | The saved regular file was read and its digest verified. |
| `excluded` | The path falls outside the saved rules. This cannot establish whether the file existed. |
| `absent` | The path was missing from this save. Search older versions separately. |
| `directory` | The save contains entries below the path. Name a file inside to verify it. Empty directories have no manifest entry. |
| `link` | The path or an ancestor was a symbolic link. Handoff never follows it. Use whole-save recovery to inspect the link. |
| `unrecorded` | No linked action was found for this session. |
| `unknown` | Evidence could not be verified. Handoff exits 3. |

For a verified file, append `--into NEW_DIR` to the returned
`file_coverage.preview_argv` to recover just that file. Executing the
array without those extra arguments can display its contents. See
[find](FIND.md) for other saves, including older actions and checkpoints.
An earlier verification is no guarantee that the stored bytes will
remain available. The recovery command verifies them again.

## Start and finish a task

Register the main project once with `ckpt projects add ~/src/app`. A
linked worktree belongs to the same project. Use the same Linux account
and state directory as your other agents and cleanup jobs.

```sh
cd ~/src/app-fix
ckpt agent start --agent worker-7 --task 'Fix parser recovery'
ckpt agent status
# Review the work, preserve anything worth keeping and stop all writers.
ckpt agent finish
```

The last command asks for confirmation on a terminal. You can also supply
the session ID printed at start. Starting from a subdirectory selects its
checkout root. To reserve a different checkout, pass its real path to
`start`. A second session on an occupied checkout is refused. Use
`ckpt agent list` to find the owner.

Choose or create the checkout through your usual Git or agent workflow.
For a managed workspace, `ckpt ws new` can create one before you start.
Starting a session requires no store, adoption, checkpoint or background
service. It does not create a branch or change your index. Use trusted
repositories because Git status can invoke configured clean filters.

## Integrate separate start and finish hooks

The following Bash example uses `jq`. An existing target must be a direct
child of a [registered external build parent](AGENT-BUILDS.md). Omit
`--target` and the Cargo export if no such directory is needed.

```bash
set -e
cd ~/src/app-fix
started=$(ckpt agent start --task 'Fix parser recovery' --agent worker-7 \
          --target ~/builds/app/parser --json)
session=$(jq -er '.session.session_id' <<<"$started")
CKPT_AGENT_SESSION="$session"
CARGO_TARGET_DIR=$(jq -er '.env.CARGO_TARGET_DIR' <<<"$started")
export CKPT_AGENT_SESSION CARGO_TARGET_DIR
cargo test --locked
ckpt agent status "$session" --json
```

Save the ID with your job before starting writers. Set the returned
environment only for this job. Checkpoints cannot change the shell that
ran it. A start with a target publishes both reservations together. On
failure, check the error and reconcile any prior session before retrying.

Review staged, unstaged, untracked and ignored files, in-progress Git
operations and local commits. Save work by the project's usual method.
For a managed workspace, consider `ckpt ws save` and check its exclusions.
Hand off the checkout path, branch or commit, outstanding edits and test
results. When all writers, including descendants, have stopped and the
checkout can be released, run the following in the same shell.

```sh
ckpt agent finish "$session" --json
unset CKPT_AGENT_SESSION CARGO_TARGET_DIR
```

Finish ends only this session and its own optional claim, even if the
checkout disappeared. It leaves Git, workspace release state and files
alone. Review a new `ckpt cleanup plan --json` separately. Any earlier
approval for the tree is stale. An active session can veto cleanup, but
it cannot stop independent processes, Git, or other users changing files.

## Recover after interruption

Use `ckpt agent list --json` to locate an interrupted task and
`ckpt agent status ID --json` to inspect it. If output was lost during
start or finish, check the exact checkout, task and owner before acting.
Leave the session active while ownership is uncertain. When the original
job is known to be done, finish its exact ID. Repeating a finish preserves
the recorded time while the record exists. An old ID cannot finish a new
session. Keep the ID if moving the checkout. Path lookup uses the original
location and directory identity.

## Command contract

- Bare `ckpt agent` prints the bundled skill without opening Git or
  account state. With `--json` it returns `action: "guide"`, the executable
  path and the same text in `instructions`.
- `start` accepts a printable task of up to 512 bytes and an optional
  printable agent name of up to 128 bytes. It returns `session`, `git`,
  `advice`, `status_argv`, `finish_argv` and an `env` object for the caller.
  The returned Checkpoints commands use the running binary's absolute
  path when available. This also works from a different directory.
- `registered` means this invocation newly added the project.
  `session.runner` records how it started. A live runner omits
  `finish_argv` from status. Check `target_source` and `session.target`
  to confirm which build directory, if any, was reserved.
- `status` and `finish` use an explicit ID first, then
  `CKPT_AGENT_SESSION`. With neither, status looks up the current checkout.
  For finish, JSON and redirected I/O require an ID or the environment
  variable. A stale ID fails without falling back to the current directory.
- `session.head` is the starting commit when known. `git` is a fresh
  observation at the command, or null when unavailable. Git's counts omit
  ignored files. Hidden tracked files may have unseen edits. The
  `unpushed` count uses local remote-tracking refs without fetching.
  Treat supplied argument arrays as separate arguments, never shell text.
- `list` returns `sessions` without probing any checkout. The account keeps
  the latest session per path and at most 256 finished sessions. Active
  sessions are never aged out.
- The account catalog lives in `$XDG_STATE_HOME/ckpt/builds.json` or
  `~/.local/state/ckpt/builds.json`. Anyone with access to this account
  can inspect IDs and task descriptions. Keep secrets out of task names.

To give a compatible agent the workflow, copy the
[checkpoints skill folder](../skills/checkpoints/SKILL.md) into its
skills directory. For Codex, the default destination is
`~/.codex/skills/checkpoints/SKILL.md`. When copying just the skill, put
`ckpt` on PATH or tell the agent the executable's absolute path.

## Pass a job to the next agent

Read the handoff in `ckpt agent finish ID --json` or `ckpt agent run --json
-- PROGRAM`. Keep these receipts private. They include session identifiers
and the task label. To share a smaller report without those fields, run
`ckpt agent handoff ID --json` or the response's `handoff_argv`. This
refreshes the observations, so later edits may appear. The summary works while
the job is running and after it finishes, until its session record is
superseded or evicted. Save the summary if you need a longer-lived receipt.

- Check `checkout_current` first. When the original identity or registration
  cannot be confirmed, Git and workspace observations are withheld.
- `session.state` describes the job. `build_claim` describes its particular
  reservation and can be `held`, `released`, `none` or `unavailable`.
  A newer job may already use the same target. Never reuse it from this
  report. Let the next session request its own reservation.
- `workspace.ownership` distinguishes primary, external, protected and
  managed checkouts. `released_at` records a separate workspace release.
  Handoff is read-only and session finish never releases a workspace.
- `session_saves_files` is false. The reservation itself makes no save.
  `action_capture` summarizes linked receipts. Values in priority order
  are `unknown` (unavailable history), `unrecorded` (no linked actions),
  `pending`, `before_only` and `recorded`. Counts in `actions` show
  overlapping conditions. Only `handoff --path` verifies a file.
- An [explicit action capture](ACTIONS.md) started with the job's
  `CKPT_AGENT_SESSION` in the same active checkout stores a digest of the
  session ID. `actions.linked` counts these receipts and `actions.recent`
  shows up to 25, latest first. `actions.pending` counts pending captures and
  reversals across all linked actions. `actions.before_only` counts actions
  with only a starting save, including abandoned captures. Counts can overlap.
  Records identify recovery points. They do not verify the stored bytes or
  prove coverage of every edit. Finish never closes an action for its owner.
- `cleanup_review.head_changed` compares the two known commit IDs, or is
  null when either is unavailable. `outstanding` lists observations including
  local changes, pending actions and active reservations. Git reports the
  whole checkout. Edits can predate the job or belong to another writer.
- `cleanup_review.state` is `unknown` for incomplete evidence, `active` for
  a live session or claim, `primary` for a finished job in the main checkout
  and `preserve` for outstanding work in a linked checkout. `review` means
  request a new cleanup plan and inspect ignored files, exclusions, owners
  and active processes. None of these states authorizes removal.
- Check `incomplete` on every receipt. Standalone `handoff` also returns
  exit 3 for incomplete observations. A busy or damaged action history has
  `actions: null`. Use `history_argv` to inspect history and
  [find](FIND.md) to locate previous versions. Only a fresh cleanup plan
  can tell you which worktrees are selectable.
