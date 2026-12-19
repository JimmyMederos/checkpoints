# Reuse a released Linux workspace for the next build

Recycling keeps a workspace's path and unchanged source files so the next
build can reuse output associated with that path. It saves and verifies the
previous owner's non-rebuildable files before clearing them. This workflow
is experimental and intended for cooperating agents under one account on a
local filesystem. This page is about Linux; recycling also runs on Windows, where
no helper is needed and [other rules apply](CLI.md#ws-new---recycle-on-windows). Start with a disposable clone of your project.

The useful measure is time until the next build and its checks finish,
including workspace preparation and configuration. A faster checkout alone
does not establish a useful improvement.

Recycling is not, so far, a speed advantage over reusing a plain Git worktree
at the same path (`git checkout` plus `git clean` keeping the build output):
in our measurements that baseline kept the same build output and was as fast
or faster. What recycling adds is safety: the previous owner's files are
saved, verified and restorable, and a tree that a running process still uses
is refused.

## Prepare the project

Build `ckpt` using the [installation instructions](../README.md#install).
Run `ckpt ws setup-holder-scan` to print the installation commands and the
sudoers entry for the [holder-scan helper](CLI.md#installing-the-holder-scan-helper).
After following the instructions, run the setup command again: it prints
each check (helper installed, owned by root, listed by `sudo -n -l`, runs
without a password) and which one is missing. Then pass `--sudo-scan` when
recycling or reclaiming stale workspaces, or set `CKPT_SUDO_SCAN=1` in the
environment that runs them to make it the default
([details](CLI.md#making---sudo-scan-the-default)).

This step is not optional on a machine people log into. Your own
`systemd --user`, `(sd-pam)`, `ssh-agent` and `sshd-session` processes do
not allow inspection without privilege, so without the helper the holder
scan cannot tell whether they use a released tree, and refuses it
(`ws/cannot-tell`). `ckpt ws new` (and `ckpt ws new --recycle`) then makes
a fresh workspace instead, and its output says so: `NOT recycled ... the
warm build ... is lost`, the processes it could not inspect, and the
commands to run (`route.next` in `--json`, and `recycle.next` with
`--recycle`).

From the disposable clone, initialize a store if it does not have one:

```sh
ckpt init --project recycle-trial
ckpt save -m 'Initial project save'
```

Review `.ckptignore` before the save. It names rebuildable output that is
excluded from rescue, such as `target/`; Git's ignore rules serve a different
purpose. Do not exclude `.cargo/`, `.env`, notes, or agent configuration just
to preserve them across workspace owners. A workspace's own `.ckptignore`
takes precedence over the project's.

Choose two existing commits, `old_rev` and `new_rev`, where the second changes
code you actually build. Choose unused workspace names. Keep the shell running
these commands in the project directory, outside the managed workspaces.

## Create, build, release, and recycle

```sh
ckpt ws new first-agent --rev "$old_rev"
first_tree=$(ckpt ws path first-agent)
```

Run your trusted project setup in `first_tree`, then build and run the relevant
project checks there. Verify `git status --porcelain --untracked-files=all` is
empty and `git rev-parse HEAD` matches the intended commit.

For Rust builds stored outside the tree, key the target directory to the actual
workspace path, not the agent name. For example, with `build_cache` set to an
absolute directory outside the source trees:

```sh
build_tree() (
    tree=$1
    target_key=$(printf '%s' "$tree" | sha256sum | cut -d' ' -f1)
    export CARGO_TARGET_DIR="$build_cache/$target_key"
    cd "$tree"
    cargo build --locked
    # Run this project's relevant checks here too.
)
build_tree "$first_tree"
```

Record the original bytes or hashes of any notes, `.env`, and generated
configuration you want to verify during recovery. Keep that record outside
the workspace. Finish the first agent's work and stop processes using its
workspace, including shells whose working directory is inside it. Explicitly
release it:

```sh
ckpt ws release first-agent
ckpt ws new next-agent --recycle-from first-agent --rev "$new_rev" --sudo-scan
next_tree=$(ckpt ws path next-agent)
test "$first_tree" = "$next_tree"
```

`--recycle-from` refuses if that workspace cannot be recycled; it does not
silently create a fresh replacement. This workflow names the tree because
its build output lives outside the tree (`CARGO_TARGET_DIR` keyed by the
path): the tree itself carries none, so a plain `ckpt ws new` would judge
it not worth recycling and make a fresh tree.

## Let `ws new` choose

With build output inside the tree (a `target/` that `.ckptignore` names), a
plain `ckpt ws new next-agent --rev "$new_rev" --sudo-scan` recycles the
released tree when that is expected to be sooner than a fresh tree and a
cold build, and makes a fresh tree otherwise. The `route` line (`route` in
`--json`) says which, with the estimate: the extra seconds the switch costs
against the build seconds it saves. Set the project's typical cold build
time, less an incremental one, so the estimate fits the project:

```sh
git config ckpt.buildSeconds 90
ckpt ws new next-agent --rev "$new_rev" --sudo-scan --dry-run
```

`--fresh` always makes a fresh tree; `--recycle` takes a released tree
whatever the estimate says. See [when ckpt chooses the
route](CLI.md#when-ckpt-chooses-the-route).

## Continue the recycled workspace

Re-run trusted setup before the next build.
An ignored `.cargo/config.toml` is rescued and cleared along with other local
configuration. Regenerate it from the project's setup recipe if needed; refuse
to overwrite tracked or customized configuration. The environment-based target
routing above can instead be reapplied with `build_tree "$next_tree"`.

Build and run the same checks at the new commit. Recheck HEAD and Git status
afterward. The old `.env`, handoff notes, and owner configuration should be gone
from the active tree. The previous branch must still point to its old commit.
See [recycle behavior and refusals](CLI.md#recycling-a-released-workspace-ws-new---recycle)
for staged changes, busy trees, and interrupted operations.

## Verify the previous owner's recovery

Use a separate, unused output path whose parent exists:

```sh
ckpt ws restore first-agent --to "$recovery_path" --yes
```

Compare the recovered notes, `.env`, and local configuration with their original bytes.
Verify the restored Git HEAD when Git restoration succeeds. Recovery should not
change the new workspace; check its HEAD and status again. Do not build the
recovered tree using its old configuration without inspecting it: a restored
target-directory setting can still point at the active slot's build output.

Recycling does not clear editor or agent state stored elsewhere and keyed by
workspace path. Review that state before changing owners. See the
[recycle hazards](HAZARDS.md#recycling-a-released-workspace-ws-new---recycle) and
[restore limits](CLI.md#bringing-a-workspace-back-ws-restore).

## Decide whether it helps this project

Use [`scripts/bench-ws-recycle.sh`](../scripts/bench-ws-recycle.sh) with actual
setup and build commands, two changed commits, and an exact prebuilt `BENCH_BIN`.
Choose the layout the project uses. Include setup in readiness, and compare
default durability separately from `--no-sync`. The script's fleet mode gives
fresh and recycled builds independent copies of the same old-build compiler
cache; alternate execution order across repeated pairs.

Retain failures and individual timings. Check post-build status and actual
recovery as well as speed. A win for external Rust build output does not establish
a win for in-tree output, another ecosystem, concurrent requests, or a fresh Git
worktree baseline. Establish this benefit before adding a pre-warmed pool or
changing durability.
