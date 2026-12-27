# External Cargo builds on Linux

A build can occupy more space than its entire Git project. If agents set
`CARGO_TARGET_DIR` outside their checkouts, register the parent once. You
can inspect builds that predate Checkpoints. No agent hook is required
for discovery. The commands below are in the 0.1.3 release candidate.

## Set up once as the owner

Use a dedicated parent outside Git. Each parent belongs to one registered
main checkout. Use the same Linux account and XDG state directory for
both the owner and its agents.

```sh
cd ~/src/app
mkdir -p ~/builds/app
ckpt projects add .
ckpt builds add . ~/builds/app
ckpt builds scan
```

The main project is an explicit association. Directory names and branch
names provide no ownership evidence. The scan looks at immediate
subdirectories of approved parents. It recognizes a regular
`.rustc_info.json` or a regular `CACHEDIR.TAG` with a regular
`debug/.cargo-lock` or `release/.cargo-lock`. These are hints. A claimed
directory is visible even before the first build.

Use `ckpt builds list` for registrations and outstanding claims.
`ckpt builds remove ~/builds/app` forgets that parent and its released
claims. It refuses while a claim is active. Removing a project from
`ckpt projects` blocks scans of its registered parents. Remove build
parents explicitly if you no longer want their records.

## Use the agent's existing Cargo environment

```sh
mkdir -p ~/builds/app/ui
CARGO_TARGET_DIR=~/builds/app/ui ckpt agent run -- codex
```

Both `agent run` and `agent start` coordinate the checkout and target
in one reservation. Choose a separate directory per writer. A competing
reservation fails before launch. The runner sets an absolute
`CARGO_TARGET_DIR` for the child. A manual start returns it in `env`.

- `target_source` reports `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR`,
  `explicit` for an overriding `--target`, `unregistered` for an unmanaged
  location or `none` when neither variable supplies a path.
- Relative environment paths use the job's starting directory. Only
  existing, real, immediate children of approved parents qualify.
  Conflicting managed paths, aliases, missing children and another
  project's parent stop the launch. Outside approved parents the
  environment passes through with no reservation. Cargo configuration
  files and command-line overrides such as `--target-dir` are not inspected.
- An inherited directory may contain work from before the reservation.
  It starts with `review_only` unless empty or the same checkout previously
  released the same trusted target and a metadata scan found no later
  changes. A review-only claim protects the running job. Its release
  cannot authorize an archive, even after the idle period.

## Give an agent a build directory

Choose an existing directory directly under an approved parent. Use a
different directory for each simultaneous writer. From the main or a
linked checkout, run the build with one command.

```sh
mkdir -p ~/builds/app/ui
ckpt builds run . ~/builds/app/ui ui-42 -- cargo test --locked
```

The wrapper records a claim before spawning the command, sets
`CARGO_TARGET_DIR` to the absolute directory and starts the command in
the specified checkout. A normal exit, including a nonzero exit, releases
the claim. A signal, surviving descendant or changed checkout or target
leaves it active for review. The wrapper passes arguments directly,
without invoking a shell. Only run a command and project you trust.
A program can ignore the environment variable, write elsewhere or leave
descendants. Use explicit claims for jobs that run in the background.

For JSON, put `--json` before `--`. The child's stdout and stderr both go
to stderr. The one JSON document on stdout includes `action`, `claim`,
`release_pending` and `exit_code`. The wrapper returns the child's exit code on successful
coordination, or 128 plus the signal number for a signaled child. Read
the JSON to distinguish child failures from CLI failures.

### Hooks for an existing agent runner

1. Before starting any writer, obtain a fresh claim with
   `ckpt builds claim . ~/builds/app/ui ui-42 --json`. Retain
   `claim.claim_id` from the successful response. On a refusal, stop or
   choose a different directory. Never take over an unfamiliar claim.
2. Set `CARGO_TARGET_DIR` to the returned `claim.path` for every build.
   A claim coordinates participating agents. Other tools may still write.
3. When all writers and background jobs have stopped, run
   `ckpt builds release "$claim_id" --json`. Repeating release for the
   current claim preserves the original timestamp. A superseded ID
   cannot end a later claim.

The label is for display. The claim ID prevents stale releases and does
not authenticate people on a shared account. Claims have no timeout. If
the wrapper dies, launch fails or the result is lost, use
`ckpt builds list --json`, reconcile the owner and running jobs and
release the exact ID only when finished. An orphaned claim can be
released even after its directory disappears.

## How to act on a report

```sh
ckpt builds scan --json              # only the approved external parents
ckpt cleanup scan                    # refresh builds and linked worktrees
ckpt cleanup status                  # read that report without opening Git
ckpt cleanup -i                      # b for live builds, h for recovery history
```

The unscoped `ckpt cleanup` preview also shows external builds. Explicit
project previews and worktree actions keep their existing scope. The
interactive `b` command always shows all registered build parents.
The optional cleanup timer includes them at its next refresh. Adding a
parent starts no timer.

| Verdict | Owner or agent response |
| --- | --- |
| `in_use` | Leave it alone. A process holds the target or an agent has claimed it. |
| `recent` | Wait for the idle interval after changes and release. |
| `needs_owner` | Identify who used it. A release or the original checkout identity is missing. |
| `preserve` | Inspect unexpected contents, missing Cargo evidence or changes after release. |
| `unknown` | Resolve missing activity or clock evidence. Check the errors list too. |
| `review_released` | A released, idle build with no observed holders. Review contents, dependencies and rebuild cost with its owner. |

Every verdict is advisory. A file in a build directory may be unique.
For a released target, [preview a verified archive](BUILD-RECLAIM.md)
with `ckpt builds plan <target>`. The scan itself issues no approval.
Only a separate, confirmed build plan may remove its listed originals.
Unclaimed builds are always for inspection. A claim also protects the
checkout while active. A release never authorizes a worktree handoff.
Use an [agent session](AGENT-SESSIONS.md) to hold a checkout and target
together across commands.

A scan reports regular-file allocation. Hard-linked files count once per
target under `hardlinked_bytes` and stay out of `allocated_bytes`. Shared
extents, filesystem compression and concurrent writes can affect actual
space usage. `review_bytes` counts only `review_released` input. Target
paths are checked against the registered directory identities. A target
that contains a link, special file, nested repository or unreadable entry
can appear under `errors` instead of `targets`. Child symlinks in the
parent are skipped. The walk refuses to enter mounted subdirectories.
Scans sample a running system. Processes can start after a check.

By default review requires 24 hours of inactivity. A short
`--idle` is useful for testing. Exit 3 indicates an incomplete scan
or stale status. Check both `targets` and `errors` in the JSON result.
A change to claims or parent registrations invalidates the build section
of the saved report. Ownership changes can hide affected worktrees as
well. Run `ckpt cleanup scan` to refresh both.

### Upgrading the account catalog

Upgrade every agent and timer on the account to 0.1.3-rc.3 or later
before using the runner or automatic claims. This build
reads schemas 1 and 2. Wrapped sessions and automatic claims write schema
3 so older writers refuse to erase their protections. A parent registration
alone stays compatible. Legacy releases have no saved checkout identity and cannot
authorize archival. Active legacy claims protect all worktrees of the associated project
because a moved checkout cannot be traced. Reconcile those claims and
release them only when the writers stop. For future work start a new claim before
the build. Do not claim historic output just to make it removable.
