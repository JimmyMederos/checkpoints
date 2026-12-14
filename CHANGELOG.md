# Changelog

## Unreleased

- **Faster `ws new` on large trees:** without `--threads`, a large tree gets
  more writers (one per 64 MiB of content, up to 32 and the core count), and
  on Linux the filesystem journal commits the new files as they are written,
  so the syncs after the tree no longer wait for all of them at once.
- **`ws new` keeps the fast path in repositories that borrow objects**
  through `objects/info/alternates` (`git clone --shared`, `--reference`)
  instead of falling back to a Git checkout.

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
