# Upgrading a checkpoint store

New stores use schema 3.0. To check an existing store without changing it,
run `ckpt upgrade --dry-run` in the project root on Linux or Windows. Use
`--store <directory>` on each command for a store elsewhere.

**Upgrade before enabling protection.** ckpt 0.1.1 can move a worktree's
head past automatic saves during undo. A later collection can then lose
those saves. That version also cannot read split file lists. It refuses to
open schema 3.0, so it cannot start an undo on the upgraded store.

You can keep using a 1.x or 2.x store for ordinary saves. They continue
to write inline file lists. A 1.x store also keeps its objects loose.
On Linux, `ckpt protect status` and `ckpt protect off` remain available.
Other protection commands require schema 3.0. On macOS, `ckpt upgrade`
is unavailable and existing stores can stay on their current schema.

## Before changing the store

1. Stop timers with `ckpt protect off` if enabled. Pause agents, scheduled
   jobs and any other writers on every machine. Wait for running commands
   to exit, including commands waiting for the store lock. A process that
   has already opened the store may have read the old version.
2. Keep a private, complete backup of the store outside the project. It
   can include ignored files and secrets. Back up any unsaved work too.
   If you need [sealed environment values](CLI.md#sealed-environment-values-in-old-stores),
   keep a compatible pre-upgrade copy and the key. Version 0.1.1 was the
   last reader for that lane.
3. Update every copy of `ckpt` and `checkpoint-recover`, including paths
   used by agents and automation. Check `ckpt --version` at those paths.
   This development build reports `0.1.2-dev`.

**Used an earlier development build?** Some builds reported 0.1.1 and
wrote split file lists or automatic saves under an older schema. Use the
new build for verification and upgrade those stores before resuming work.
A released 0.1.1 executable can still open them until you upgrade.

## Upgrade and check

Run these one at a time. Stop and investigate if verification cannot
confirm the store is intact.

```sh
ckpt verify
ckpt upgrade --dry-run
ckpt upgrade
ckpt verify
```

The upgrade rewrites `store.json` under the store lock. Existing records,
checkpoint IDs and objects stay in place. The next save may make one new
checkpoint for the same files as it switches codecs. Repacking is optional
and separate. If you need it, preview with `ckpt upgrade --repack --dry-run`
before running `ckpt upgrade --repack`.

On Linux, run `ckpt protect` to set up or refresh protection and check
`ckpt protect status`. Restore a previously enabled timer with
`ckpt protect --auto`. Resume jobs only after checking their executable paths.

An interrupted upgrade can be run again. There is no in-place downgrade.
Keep the upgraded store and any later work separate if you return to the
backup. Editing the version field or replacing only `store.json` cannot
convert newer saves.
