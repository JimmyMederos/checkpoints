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
commands. It depends on the agent following the instructions. A runner
that needs to enforce the lifecycle can call the same commands directly.
A setup-only request registers the project and leaves no session running.
Registration puts the project in the account catalog, so any existing
inventory timer includes it on the next scan.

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

## Integrate a runner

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
