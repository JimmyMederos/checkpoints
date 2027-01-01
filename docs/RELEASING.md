# Releasing

Releases are built by `.github/workflows/release.yml` on GitHub-hosted
runners. Pushing a `v*` tag publishes one.

## Linux 0.1.3 review point

0.1.2 can inspect ordinary Git worktrees and rescue wanted files before
cleanup. For 0.1.3, a developer should also be able to hand an existing
checkout to an agent, keep concurrent Cargo builds separate and get space
back after the job. No service or prior checkpoint should be necessary.

Run the check on a **trusted native Linux archive** with its `SHA256SUMS`
beside it. Use `--sums FILE` for a separate checksum file. It needs Python
3.10+ with venv, Node.js, a C compiler, Git, Cargo with rustc and a linker, GNU readelf and Bubblewrap
with unprivileged namespaces. These are test dependencies only.

```sh
python3 scripts/check-linux-candidate.py "/path/to/ckpt-$(uname -m)-unknown-linux-gnu.tar.gz"
```

The release workflow runs this check on both Linux architectures before
upload. It checks the digest, bundled guide and glibc 2.34 compatibility
of all three executables. It runs the packaged CLI offline with a disposable
home, private process list and read-only host filesystem. A pass requires
all of the following.

- Preview an unregistered project without creating a store or registering
  it. Protect staged and unstaged edits and a live agent's worktree and build.
- Reuse a warm target in its own checkout. Reject an assigned target
  from another checkout. For two versions of the same crate, run the
  passing test in A and observe the *intended failing test* and Cargo
  exit 101 in B, with a third job holding a separate reservation.
- Reject a stale cleanup approval. After a fresh explicit handoff, move
  the tree back with the last edit, ignored settings and branch intact.
- Archive a real executable, measure fewer allocated blocks for the gzip
  copy, then recover to a new directory and compare SHA-256 with the original.
- Verify local guide links in the archive and the optional [feature names](CLI.md)
  advertised by the packaged executable. Run Python and Node imports before
  and after approving a single artifact archive in the mixed proposal.
  The explicit archive reviewer must find both installed libraries. The
  recommended actions must leave them and the unselected checkout alone.
- Keep the unpushed commit, recover its archived artifact, then record an
  agent deleting an untracked note and recover just the note from its handoff.
- Include the action recovery and validation guides. In a linked checkout,
  reject a stale undo, recover an unstaged draft separately and verify that
  excluded files stay out of the copy. Undo and redo must preserve the Git
  index and an independent edit.

The Linux packaging job also runs `scripts/demo-agent-recovery.py` on the
staged executable. It checks the agent receipt, review batch, per-device
storage projection, late edits, individual file comparison and recovery,
and moving a quarantined tree back. The archive includes the
[file recovery](FIND.md) and [storage](STORAGE.md) guides.

Exit zero and a JSON receipt identify the tested archive, build and payload
savings. The figure excludes metadata and is not a free-space guarantee.
On failure, keep the failing case, fix the cause and rerun on a fresh
package. Missing process visibility or an unavailable sandbox fails the
check. Never substitute a live catalog or skip a refusal.

A local pass qualifies the archive for review. Hosted builds, installer
checks and platform CI still gate publication. Unattended deletion, agent
scheduling and a new Git workflow are outside the 0.1.3 scope. Coordination
covers participating jobs. Cargo overrides, unknown prior writers and
source timestamp changes within one checkout remain outside this check.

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
it matches the output of `ckpt agent` byte for byte. The Markdown guides in
`docs/` ship with the archive. Links to demos and benchmark inputs outside
the package point to the build's source revision on GitHub.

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

Linux CI stages the package from the debug build on every pull request,
including Rust and documentation changes. This checks the guide links,
the expected binaries and the embedded agent instructions. Pull requests
that change the release workflow, Linux staging, acceptance, demo or
installers run the full build and test matrix without publishing.
A manual run does the same (Actions, release, Run workflow).
