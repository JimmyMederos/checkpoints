# Action validation on Linux

These are local engineering measurements for the experimental action
workflow. The CLI was built from `61882fc4` with the release profile.
The measurements used scratch projects and a private account state
directory. No installed agents, existing worktrees or timers were modified.

## What the command-line tests cover

```sh
cargo test --locked -p checkpoint-cli --test action --test action_recover
cargo test --locked -p checkpoint-cli --lib action::vault
cargo test --locked -p checkpoint-verbs action
```

The tests include an overwritten unstaged draft over a staged version, an
untracked deletion, a new file with a leading dash and space, a later
unrelated edit, a later same-file edit, a signal, a changed policy, an
overlapping call, a deleted checkout and an interrupted reversal. The Git
index must remain byte-identical. The Claude Code tests replay hook events
against a built binary, including a wrong session and a failed tool call.
They do not launch Claude Code.

## Wall time and disk growth

```sh
cargo build --release --locked -p checkpoint-cli
python3 scripts/bench-actions.py target/release/ckpt --scratch /path/on/ext4 --runs 5
```

The script uses the public Checkpoints source archive at `66916c25` and
a mixed-language Git fixture. It checks coverage, saved IDs, exact restored
bytes and an independent edit made after the action. Each round starts
with warm source files and empty private state. Elapsed time includes
process startup, command supervision and both saves for each run.
Undo and redo each include a separate preview and apply. Growth is the
difference between median allocated sizes of successive steps, counting
each inode once.

| Operation | 1,488 source files, 17,523,096 bytes | Growth | 12 mixed files, 246 bytes | Growth |
| --- | ---: | ---: | ---: | ---: |
| First no-op | 308 ms | 17,620 KiB | 114 ms | 80 KiB |
| Repeat no-op | 243 ms | 0 KiB | 85 ms | 0 KiB |
| Edit one file | 256 ms | 40 KiB | 97 ms | 16 KiB |
| Undo that edit | 349 ms | 20 KiB | 124 ms | 20 KiB |
| Redo that edit | 351 ms | 20 KiB | 118 ms | 20 KiB |

Medians of five rounds on one shared ext4 host. Source-tree undo ranged
from 199 to 634 ms. The first repeat fit in existing allocation. New
receipts still take space. This is whole-tree capture on every call and
can be expensive on larger repositories. Measure a real editing session
before enabling per-call capture widely.

## Public undo cases

Use a local checkout of the [oops-agent benchmark at 1630577](https://github.com/Arshadk07/oops-agent/tree/1630577/bench/undo).
The adapter runs the harness under bubblewrap, with private writable
scratch space and no network. It uses only the compiled CLI for snapshots,
selected reversals and retrieval of recorded content. The adapter imports
the upstream grader in the sandbox. It records the binary and input digests.

```sh
bench=/path/to/oops-agent/bench/undo
python3 scripts/bench-action-undo.py target/release/ckpt "$bench"
python3 scripts/bench-action-undo.py --declared-paths target/release/ckpt "$bench"
```

The adapter deliberately approves every eligible path to measure the
consequences. **This is unsafe as an automation policy.** Both variants
use paired start and finish calls. The second also passes the target of
each Edit and Write event. Both report pre-launch refusals separately.

| 40 cases | Exact | Partial | Recoverable loss | Permanent loss | Refused before execution |
| --- | ---: | ---: | ---: | ---: | ---: |
| Whole action | 23 | 9 | 6 | 0 | 2 |
| Declared file when available | 24 | 9 | 5 | 0 | 2 |

- Blind approval removed human edits in **three** whole-action cases.
  Declaring the target preserved an edit to another file. Two cases still
  removed human edits, one to the very same file during a tool call and
  one during a shell command. Redo restored them.
- Three other recoverable misses involved a symlink, a file becoming a
  directory and an excluded private file. An upstream recoverable grade
  can reflect the original Git copy. It does not mean Checkpoints saved an
  excluded file.
- Both variants refused nested repository deletion and overlapping calls
  before execution. No permanent losses were observed in this finite set.
  In each variant, all 28 cases in which undo changed files had exact redo.
  The other ten successful redo grades were no-ops.
- The adapter saw these cases during development. They measure behavior
  under a scripted workload, including cases in which an agent and a person
  edit concurrently. They cannot establish authorship, real-world accident
  rates or user acceptance.

## Next pilot

Use one opt-in editor integration in a disposable project. Confirm an
independent user can find the right action, explain omissions, recover a
draft and distinguish a simultaneous edit from a later conflict. Record
time per call, allocated space over a day, missed hooks and reasons people
disable capture. Keep in-place choices human-reviewed.
