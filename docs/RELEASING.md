# Releasing

Releases are built by `.github/workflows/release.yml` on GitHub-hosted
runners. Pushing a `v*` tag publishes one.

## Cut a release

1. On a branch, set `version` under `[workspace.package]` in `Cargo.toml`
   (every crate inherits it) and run `cargo build` so `Cargo.lock` follows.
   Add the release's notes to `CHANGELOG.md`. Merge it to `main` through a
   pull request, as usual.
2. Tag that commit on `main` and push the tag:

   ```sh
   git tag -a v0.1.0 -m "ckpt 0.1.0"
   git push origin v0.1.0
   ```

3. The workflow checks that the tag matches the manifest's version, then
   builds and smoke-tests every target on its own runner, runs each installer
   against its freshly built archive through the same checksum check a real
   install uses (on Windows under both PowerShell 7 and Windows PowerShell
   5.1, including the PATH update), and publishes the release:
   the archives, `install.sh`, `install.ps1` and `SHA256SUMS`. Release
   notes are generated from the merged pull requests. Edit them on GitHub
   afterwards if needed.

A failed build publishes nothing. Fix it on `main`, delete the tag
(`git push origin :refs/tags/v0.1.0`, then `git tag -d v0.1.0`) and tag
again.

## What ships

| Archive | Built on | Contents |
|---|---|---|
| `ckpt-x86_64-unknown-linux-gnu.tar.gz` | ubuntu-22.04 | `ckpt`, `checkpoint-recover`, `ckpt-holder-scan` |
| `ckpt-aarch64-unknown-linux-gnu.tar.gz` | ubuntu-22.04-arm | same |
| `ckpt-aarch64-apple-darwin.tar.gz` | macos-15 | `ckpt`, `checkpoint-recover` |
| `ckpt-x86_64-apple-darwin.tar.gz` | macos-15-intel | same |
| `ckpt-x86_64-pc-windows-msvc.zip` | windows-2022 | `ckpt.exe`, `checkpoint-recover.exe` (static C runtime) |

Linux archives include `SKILL.md` beside `ckpt`. Packaging verifies that
it matches the output of `ckpt agent` byte for byte.

Every archive also holds the licenses and the README. The binaries come from
the `dist` profile (stripped, thin LTO) and carry the commit they were built
from: `ckpt --version`.

The Linux builds need glibc 2.34 or later (RHEL 9, Debian 12, Ubuntu 22.04 and newer). `install.sh` checks before it installs. musl systems (Alpine) build from
source. `ckpt-holder-scan` is not installed by `install.sh`: it only works
from a root-owned path that a sudoers rule allows (`ckpt help ws reclaim`,
`--sudo-scan`).

Nothing is code-signed yet. On macOS, files downloaded with `curl` (the
installer) carry no quarantine flag, so Gatekeeper does not block them. A
browser download of the archive does get the flag (`xattr -d
com.apple.quarantine ckpt` clears it). On Windows, Defender scans files that
an unsigned program writes. That works, but it is slower than for a signed
one.

## Trying the workflow without releasing

A pull request that changes the workflow or either installer runs every
build, smoke test and installer test, and publishes nothing. So does a manual
run (Actions, release, Run workflow).
