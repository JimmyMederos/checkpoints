# Archiving idle external Cargo binaries on Linux

Use [build registration and claims](AGENT-BUILDS.md) to track a dedicated
`CARGO_TARGET_DIR`. Discovery works even for old, unclaimed directories.
Archiving requires a completed claim that records the target and checkout
identities. A scan result, agent label, or old claim without a checkout
identity cannot authorize a removal. Automatic reservations of unverified
old output stay `review_only`. Even after release, planning an archive
for that output fails with `builds/needs-owner`.

## Inspect one target

```sh
ckpt builds scan
ckpt builds plan ~/builds/app/ui
```

The plan reads the target and prints every file it would replace with a
compressed copy. Check the original paths and rebuild cost. Run the exact
`ckpt builds apply` command it prints only when you want those files moved
to an archive. It includes the target, selection ID, `--yes` and the scan
options. The default idle interval is 24 hours from release. Both commands
require a complete process inspection. See `ckpt builds --help` for options.

Agents can request `--json` and present `files`, `allocated_bytes` and
`apply_argv` for review. Each file has its original `source` relative to
the target, its SHA-256 and its eventual `recovery_path`. The byte total
is allocation in the selected files. Savings depend on compression and
the filesystem. No scan or timer runs apply.

## What qualifies

- The registered project, claiming checkout, build parent and target
  must still match. Changes since release, active owners, busy Cargo
  locks, open files and incomplete scans block the action.
- Only simple, recognized Cargo layouts qualify. Unknown entries,
  including hidden files, symlinks, nested repositories, crossed mounts
  and special files block the whole batch. Cargo may hard-link library
  metadata or libraries inside one target. Those stay in place. A hard
  link extending outside the target blocks the batch.
- One to 32 ordinary single-link ELF executables owned by this account
  must qualify. Each must occupy at least 1 MiB, have a length of 1 to
  192 MiB and have a sibling `.d` file naming its exact absolute path.
  Checkpoints accepts simple names directly in `debug` or `release`, or
  names ending in a 16-digit Cargo hash in `deps` or
  `build/<package>/<hash>/out`. A directory with hard-linked executables,
  generated build-script output or unsupported names can be ineligible
  even if the scan calls it `review_released`.
- Apply repeats inspection under the account lock. A changed selection,
  claim or agent session invalidates the ID. Participating agents and
  Cargo respect advisory locks. A separate writer can still start or
  change files, so keep writers stopped until apply returns.

## What happens on disk

Checkpoints writes private gzip copies under the project's output
archive in the account state directory. It requires a verified reduction
in allocated space for each executable. It syncs every copy and the
manifest, rechecks the selection and processes, then removes only
individual verified originals. Directories, dependency information,
libraries and incremental data stay in place. No Git operation changes
the working tree. A later build can recreate removed executables.

The JSON result includes `archive.directory`, `recovery_argv`,
`archive_allocated_bytes` for the gzip members,
`allocation_reduction_bytes` for the difference between originals and
gzip members, and `volumes` with observed free-space changes. Those
changes include concurrent writes and may lag on filesystems with
shared blocks or delayed frees.

## Recover or inspect an interrupted run

```sh
ckpt cleanup history ~/src/app
ckpt cleanup recover /path/to/archive ./recovered
```

Use a fresh destination. Recovery verifies all members before publishing
the directory. It writes `target/<profile>/<basename>` there, including
for hashed test binaries. The receipt preserves the original relative
path in each member's `external_source`. Duplicate recovery paths are
refused during planning. Recovery keeps the archive and leaves the
original target alone. Run only binaries you trust.

A handled refusal before manifest publication rolls back unchanged members
from this attempt. Check the reported directory if rollback stops.
An interruption before the manifest is durable leaves the originals in
place and may leave incomplete copies. An interruption during removal
can leave some originals and a complete archive. Inspect history and the
target before retrying. Checkpoints never automatically prunes these
archives.
