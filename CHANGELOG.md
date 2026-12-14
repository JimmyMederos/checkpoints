# Changelog

## Unreleased

- **Windows: bind links are never crossed.** A bind link (Windows 11 24H2,
  administrators only) inside a project or store is treated as a mount
  point: `save` skips it and says so, a restore that would write or delete
  through it refuses `fs/mount-boundary` before changing anything, `gc` no
  longer removes the file behind a stale staging name that is one, and
  `ws status` does not count its bytes. Before, `save` captured the files
  behind it, `take` overwrote and deleted them, and `gc` deleted one. ckpt
  now refuses `fs/mount-guard-unavailable` on a Windows volume that cannot
  list an entry's names or gives no file ids (FAT, exFAT, some network
  shares), or has 128-bit file ids (ReFS); NTFS is the supported filesystem.
- **Windows: removing a junction as a link.** The unlink used by `ws new`'s
  cleanup of a failed run could not remove a directory junction or directory
  symbolic link; it now removes it as a link and never what it points at. A
  real directory, or a cloud-files placeholder directory, is still refused.
- **Windows: `ws new` checks the parent folder's permissions**
  (`ws/new-parent-unsafe`), as it already did on Linux.
- **Windows: `ws status` measures ignored folders through open handles**, so
  a folder whose name ends with a dot (which Windows path calls cannot open)
  is counted instead of reported unreadable.
- **Windows: `ws new` flushes the Git registration folders it writes.** The
  flush was skipped, because the plain open used cannot open a folder there.

## 0.1.0

The first release. Linux is the main platform. Windows (NTFS) and macOS
(APFS, 15 or later) are experimental and run a subset of the commands; see
[docs/CAPABILITIES.md](docs/CAPABILITIES.md). Until 1.0, the on-disk format
and the command line may change between versions.

- **Save points** of a whole project directory, stored by SHA-256: `init`,
  `save`, `log`, `diff`, `load`, `take`, `restore-files`, `undo`, `gc`. Every
  command that overwrites or deletes files saves them first.
- **Integrity checks** that answer intact, damaged or cannot tell: `verify`
  and `prove`.
- **Recovery without `ckpt`:** the separate `checkpoint-recover` binary
  extracts files from a store.
- **Agent workspaces** (experimental): `ws new`, `ws release`, `ws reclaim`,
  `ws restore` and `ws new --recycle` on Linux; a subset on Windows and macOS.
  Cleaning up a finished workspace saves and verifies its unsaved files first.
- **Release builds** for Linux (x86-64, Arm), macOS (Apple silicon, Intel) and
  Windows (x86-64), with one-command installers. The binaries are not
  code-signed yet. `ckpt --version` names the build.

Known limitations are in [docs/HAZARDS.md](docs/HAZARDS.md).
