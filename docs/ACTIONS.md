# Recover a command or tool call on Linux

**Experimental.** Build `ckpt` from source. Use a trusted local project.
A Git checkout and an ordinary directory work the same way. You can try the
following drill in a disposable folder without setting up an agent, a
timer or a project store.

## Five-minute drill

Use your own account with an absolute home or XDG state directory. Run each
command from the same terminal. Keep the temporary directory until you have
inspected both copies.

```sh
demo=$(mktemp -d)
mkdir "$demo/project" "$demo/state"
export XDG_STATE_HOME="$demo/state"
cd "$demo/project"
printf 'unfinished draft\n' > app.py
printf 'check edge case\n' > test.txt
printf 'example only\n' > .env
ckpt action preview --json
ckpt action run --task example -- sh -c 'echo replacement > app.py && rm test.txt'
ckpt action history
```

Copy the ID printed beside `complete`. The next commands use `ID` as a
placeholder. Write another file after the run to check that it survives.

```sh
echo 'keep this' > later.md
ckpt action diff ID
ckpt action recover ID before --into ../original
cat ../original/app.py ../original/test.txt
ckpt action undo ID -- app.py test.txt
```

The last command only previews. Inspect the diff and stop every writer.
If the two paths are ready, run the command printed by the preview. Check
that both originals are back and `later.md` remains. Preview
`ckpt action redo ID -- app.py test.txt` to reverse that choice.
The sample `.env` stays in the project and is absent from the recovered copy.
Close this terminal or restore your prior `XDG_STATE_HOME` after the drill.

## What gets saved

Run `ckpt action preview --json` at the project root **before opting in**.
Review `included`, `excluded`, `patterns`, `bytes` and `blocked`. Preview
observes names, types and sizes. It creates no history and cannot prove a
later read or write will succeed. If the project has private data, add
explicit exclusions and preview again.

- A local `.ckptignore` takes priority. A linked Git checkout can inherit
  the primary checkout's policy. Without a file, the action looks for
  Git-ignored output with recognized build markers. An empty policy opts out
  of that detection. Explicit rules can exclude tracked source.
- Actions additionally omit common private names, including `.env`,
  `.env.*`, `.ssh`, `.npmrc`, `*.pem`, `*.key` and the `.checkpoints`
  directory at any depth. See preview for all case-sensitive patterns.
  **These are name checks.** Git-ignored files, credentials under other names,
  and secrets inside source files can still be saved. The ordinary save,
  cleanup and protect workflows have their own policies.
- Git metadata, the index, commit history and empty directories are outside
  the files snapshot. The command you launch can still change or delete
  them. Checkpoints refuses observed nested Git repositories, linked
  worktrees, mounts, special files and unreadable entries before launch.
  An explicitly excluded subtree is outside that inspection and recovery.
  Changing the effective rules during a run can leave the final save pending.
- Saves are **unencrypted**. The project path selects a private store under
  `$XDG_STATE_HOME/ckpt/actions/`, falling back to `~/.local/state/ckpt/actions/`.
  Keep state outside projects and Git repositories, on a durable filesystem.
  The stored directory identity prevents a replacement project at the same
  path from applying old reviews. Avoid symlinks and `..` in project paths.
  If Linux renumbers the store's device, history and separate recovery
  still work when the inode and directory birth time match. New captures
  and in-place reversals require the original project identity. If Linux
  renumbers the project device, pause hooks and use history and separate
  recovery with the original project path.
  A process with your privileges can still destroy history. Keep backups
  on separate storage.
- Blobs are shared within a project. There is no automatic purge. Monitor
  account storage, especially on high-churn projects. The per-project receipt
  file is capped at 16 MiB. A write beyond the cap refuses. Never run
  cleanup, GC or normal head-management commands against this private store.

## Choose the capture boundary

All commands accept `--root DIRECTORY` (default current directory). The
working directory of `run` is the root. Use `--json` for automation except
on the hook, which uses its host's input and exit protocol.

**A foreground job.** Run `ckpt action run --task refactor -- PROGRAM ARGS...`.
The before receipt is durable before launch. The process supervisor waits
for exit and checks for surviving descendants. A normal nonzero exit still
gets an after save. With `--json`, child stdout goes to stderr so stdout
contains only the receipt. The command and its arguments are omitted from
the receipt. Supply only a non-sensitive label. The wrapper preserves
nonzero child status. A successful child with an unconfirmed final save
returns 3. Inspect `state`, `exit_code` and `pending_reason`.

For a coordinated job you can run `ckpt agent run -- /path/to/ckpt action run -- PROGRAM ARGS...`
from a registered checkout. Keep one layer of action capture. A whole
agent session can contain many edits by different writers.

**One tool call.** Run `ckpt action start --path src/file.py --json` before
the edit. Save the returned `id` with that tool call. Once it stops, run
`ckpt action finish ID --json`, including when the tool reported failure.
A declared path restricts in-place reversal to that one file. Both saves
still cover the project. Omit `--path` for a multi-file operation. Only
one action can be pending per project. Stop when a start fails. Never finish
a different call to make room.

### Optional Claude Code hook

The [Claude Code hooks reference](https://code.claude.com/docs/en/hooks)
describes command hooks and tool events. After previewing a trusted project,
you can merge the example below into its local settings. Replace
`/absolute/path/to/ckpt` with the trusted executable. Keep existing hooks.
There is no automatic installation.

```json
{
  "hooks": {
    "PreToolUse": [
      {"matcher": "^(Edit|Write)$", "hooks": [
        {"type": "command", "command": "/absolute/path/to/ckpt action hook --root \"$CLAUDE_PROJECT_DIR\" || exit 2"}
      ]}
    ],
    "PostToolUse": [
      {"matcher": "^(Edit|Write)$", "hooks": [
        {"type": "command", "command": "/absolute/path/to/ckpt action hook --root \"$CLAUDE_PROJECT_DIR\" || exit 2"}
      ]}
    ],
    "PostToolUseFailure": [
      {"matcher": "^(Edit|Write)$", "hooks": [
        {"type": "command", "command": "/absolute/path/to/ckpt action hook --root \"$CLAUDE_PROJECT_DIR\" || exit 2"}
      ]}
    ]
  }
}
```

The adapter reads one JSON event up to 16 MiB on stdin. It pairs the
session, tool call, tool name and absolute file path and stores a digest,
the tool name and relative target. It emits no permission decision. Failure
returns 2. A pre-hook failure can block an edit. A post-hook failure cannot
prevent a change that already happened. A skipped or timed-out event can
leave an uncovered edit or a pending action. Check history after a trial.
This covers Edit and Write only. It does not cover shell commands, other
tools or external processes. The integration tests replay events through
the compiled CLI. A live agent pilot is still needed.

## Review and recover

`action history --json` returns `root`, `store` and `actions` in creation
order. Each row includes `id`, `state`, `started`, `ended`, `task`, checkpoint
IDs `before` and `after`, a policy digest, `target`, `revision` and `undone`.
Human history shows the newest rows first. Look for the declared target
beside an Edit or Write and the count of paths currently undone. The
target identifies the requested file. The diff can include other edits
from the same interval. Use full action IDs.

- `action diff ID [-- PATHS...]` compares the two saves with the normal diff
  format and display budget. It can print private file contents.
- `action recover ID before|after --into NEW_DIRECTORY` materializes a fresh
  copy. Use an existing parent outside the project and history. If the
  checkout is gone, pass the original absolute path to `--root` from a
  different directory. The same account state must be available.
- `action undo ID --json` shows the changed paths. `action redo ID --json`
  shows the subset previously undone. A row's `change` describes what
  is being reversed. `ready` means the file still matches the expected
  snapshot. `already` means it matches the desired result. `conflict`
  indicates a later change. `outside` is outside the declared file.
  `unsupported` includes links and file/directory exchanges. Use separate
  recovery for any uncertain case. There is no automatic text merge.
- Preview the exact paths with `action undo ID --json -- PATHS...`.
  Only an explicit, entirely ready selection produces a `selection`.
  After human approval, pass it back with `--pick TOKEN --yes` before
  the same `-- PATHS...`. The command checks both snapshots, root, scope,
  current contents and mode, exclusions and receipt revision. It saves
  a scoped rescue before changing files. An approved creation can be
  deleted. A different selection needs another preview.
- For a large removal, the exact-path preview sets `requires_confirm_unusual`
  and explains why in `unusual_reason`. Counts and proportions refer to the
  **selection**. Ask the user to review the deletions before adding
  `--confirm-unusual` alongside `--pick TOKEN --yes`. Without that approval
  the command leaves the receipt and files alone. This flag cannot override
  a conflict, an exclusion or missing coverage.

**Ready does not identify the author.** An edit made by someone else
during capture can match the after snapshot exactly. Never approve all
ready paths automatically. Look at the changes, coordinate with the other
writer and prefer a separate copy if in doubt.

## Interrupted work

`action/receipt-missing` can occur while another process sets up the first
capture. Wait for setup to finish and check `ckpt action history`. If the
receipt is still missing, stop writers and preserve the entire history
folder. Never create an empty receipt in its place.

A signal, surviving background process, missing post event or failed final
save can leave `pending`. Inspect history from a fresh shell. When all
writers have stopped, `action finish ID` saves the **current** files,
including later edits. `action abandon ID --yes` closes a pending capture
while preserving the before copy. Both require the original live directory.
If that directory vanished, use history and recover with its original path.

A reversal writes a `reversing` receipt before any file change. If it
stops, inspect the copies first. With no open restore journal,
`action finish ID` reconstructs the redo set from files matching either
snapshot, without changing files. When the underlying restore is incomplete,
review `ckpt restore-files --store STORE --abort --dry-run` using the store
from history. Review the rescue plan for newer edits before approving
the abort with `--yes`. Avoid `--continue` here because an ordinary restore
cannot infer action-specific deletions. Then finish and review again.
If files match neither save, `action abandon ID --yes` drops the pending
reversal bookkeeping, leaves files untouched and keeps both saves.

See [the validation notes](ACTION-VALIDATION.md) for repeatable drills and
known limitations.
