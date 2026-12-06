# Local Checkpoints workbench

A Linux reference GUI for the supported save and fresh-output recovery workflow.
It uses Python 3.11+ and browser-native HTML/CSS/JavaScript, with no dependencies.
All file, history and recovery results come from the chosen Checkpoints binaries.
No legacy replacement, deletion or broker controls are exposed.

Build the two executables from the same revision, then launch with explicit,
trusted absolute binary paths and an existing project directory:

```sh
cargo build --locked -p checkpoint-cli -p checkpoint-recover
python3 scripts/reference_gui/server.py \
  --ckpt "$PWD/target/debug/ckpt" \
  --recover "$PWD/target/debug/checkpoint-recover" \
  --project /absolute/path/to/project
```

Open the random session URL printed by the server. The browser does not open
automatically. Keep the URL private: it grants this session access to the
allowlisted commands on your machine. Executable paths are launch-only; their
absolute paths and SHA-256 identities appear under **Trusted executables**.
The binaries do not expose a version flag, so the exact build is identified by
its hash. Restart the server after rebuilding either executable.

Choose **Open project** to read its registry. For a new project, initialize its
store, then save a project checkpoint before adding and saving another working
tree. Click a checkpoint in history to recover its files into a new output path.
Recovery retains partial output on failure; retry into another path. **Activity**
shows the actual argv, working directory, exit status, stdout and stderr.
Preserved, reclaiming, reclaimed, damaged or unavailable workspace rows show
recorded lifecycle state, phase, note and rescue references instead of attempting
save or file-status commands against the original path. An ordinary rescue
checkpoint can be copied into a fresh directory with explicit file-only scope.
Linked prototype rows display the recorded worktree rescue; the current registry
does not contain the common Git checkpoint ID. They direct the operator to the
linked status journal and independent bundle recovery workflow of the linked
prototype, which is not on main (it is archived at tag
`archive/prototypes-2026-11-02` in the private archive). The GUI does not expose those privileged
commands or treat a file copy as usable Git.
An unchanged save is reported without inventing a new checkpoint.
Current files lists the reported checkpoint policy, protected metadata, excluded
roots and unreadable paths. A successful save can still have capture notices;
the interface keeps their codes and sampled paths visible after refreshing
status and history. Review Activity for the full bounded command output.

The server binds only `127.0.0.1`. It checks the exact Host, Origin and per-session
authentication token, serves a fixed asset list, uses no shell, and accepts only
fixed commands with bounded inputs. Commands run one at a time, with a default
120-second timeout (`--timeout 1..600`), 256 KiB per output stream, and at most 24
retained jobs. Child environments omit inherited Git, Checkpoints and loader
overrides. Only `ckpt` may perform its own Git-related work. Stopping the server,
a timeout or an output limit can interrupt a save; inspect its result and the
store before retrying. The GUI does not claim transaction cancellation or
power-loss durability. Workspace status compares against that workspace's head;
project status compares against the project head.

Activity is held in memory for this server session. Restarting the server rotates
the private URL and clears Activity; checkpoint history remains in the store.
After an interrupted request, open the new session URL, reopen the same project
and store, and read the selected tree's status and history before retrying. A
save may have published its checkpoint before interruption, even if its receipt
did not reach the browser. Keep the full checkpoint IDs from successful receipts.
Recover an exact ID into a fresh output path and compare its contents when the
outcome is uncertain. Keep any partial recovery directory for inspection and
choose another path for a retry. Ctrl-C and SIGTERM stop and join the active
command; this is process cleanup, not transaction rollback. A forcibly killed
server cannot report or certify the outcome of its children.

The browser can select directories and the store path, but cannot choose an
executable or supply arbitrary command arguments. This is a local operator tool,
not a service intended for multi-user hosting or exposure beyond loopback.

Run the command/authentication boundary suite and a real two-save recovery
rehearsal through the HTTP API:

```sh
CKPT_REFERENCE_CKPT="$PWD/target/debug/ckpt" \
CKPT_REFERENCE_RECOVER="$PWD/target/debug/checkpoint-recover" \
python3 -m unittest discover -s scripts/reference_gui/tests -p test_server.py -v
```

Without both executable environment variables, the real workflow test explicitly
skips; boundary tests still run using purpose-built child executables. Browser
visual/accessibility review is separate from these server tests.

Run lifecycle renderer/control checks without a browser or dependencies:

```sh
node --test scripts/reference_gui/tests/test_lifecycle.cjs
```

For a retained real repository rehearsal, this command clones a Checkpoints
revision into an isolated lab, edits its documentation and executable mode,
saves Git-ignored notes, restarts the HTTP server, then independently compares
an older recovered version's paths, hashes and modes. It also checks the active
source, Git metadata after adoption, and isolated original snapshot stay intact.
The lab must not exist; all outputs and raw jobs remain there for review.

```sh
python3 scripts/reference_gui/rehearse_repository.py \
  --source "$PWD" --revision HEAD --lab /absolute/path/to/new-lab \
  --ckpt "$PWD/target/release/ckpt" \
  --recover "$PWD/target/release/checkpoint-recover"
```
