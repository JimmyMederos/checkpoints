# Save an agent tree and recover its files

Checkpoints works alongside Git. Keep using Git for commits, branches, review
and collaboration; use Checkpoints for save points of working files, including
internal notes that Git does not track. A workspace save includes selected
tracked files as well as untracked files. It excludes protected metadata such
as `.git` and `.checkpoint-workspace`; it is not a backup of Git history,
index, hooks or local configuration.

The workflow here is Linux `init` / project `save`, then workspace `adopt`,
`status`, `save`, and independent recovery into fresh directories. Windows NTFS
supports ordinary project save and restore commands and, as experimental,
`ws new` without `--recycle` or `--recycle-from`, `ws adopt`,
`ws save`, `ws list`, `ws status`, `ws path`, `ws release`, `ws forget`, `ws verify`,
`ws reclaim` and `ws restore`; every other `ckpt ws ...` command refuses with
`cli/unsupported-on-windows`. Windows also refuses trees
containing symbolic links or junctions; see its other limits in
[HAZARDS.md](HAZARDS.md#windows-ntfs-store-save-and-the-restore-verbs). On macOS
(APFS, experimental) `init`, `save`, `load`, `restore-files`,
`undo`, `redo`, `fork`, `delete`, `overwrite`, `gc`, the reading
commands, `ws status`, `ws list` with optional `--status` and `--all`, `ws path <name|id>`,
`ws release` with optional `--undo`, `ws forget`, fresh `ws new`, and `ws verify` run.
Store writes and restore destinations require APFS. A project on exFAT can
be saved to an APFS store. Other commands and workspace modes refuse with
`cli/unsupported-on-macos`.

For a fresh workspace on macOS, run `ckpt ws new agent` in the Git project.
The destination, registry, and Git common directory each need APFS. The
default checkout is unsynced and appears as `restart_unknown` in
`ckpt ws list --json`. Run `ckpt ws verify agent` to check the files Git
watches and calls unmodified, flush them, and clear the warning. Configured
Git clean or process filters may run and write. If creation stops before it
finishes, keep its artifacts and use another workspace name. The
interrupted name stays reserved.

## Limits

This is an early-release workflow on a local filesystem. Finish file writes before
saving; capture reads current selected bytes but is not an atomic snapshot of
files being edited concurrently. Inspect the reported policy and any skipped
paths. A tree's `.ckptignore` takes precedence over the project's; an empty one
selects all otherwise eligible files. Git's `.gitignore` is a separate policy
and does not exclude a file from Checkpoints.

Use a recovery output path that does not yet exist, outside the source store.
`checkpoint-recover --out` claims a fresh directory exclusively, including for
an empty checkpoint. Existing paths (even empty directories or symlinks) refuse
with `recover/out-exists`, exit 1, and no receipt. Parent components are walked
without following symlinks; use a direct path whose parents are real directories.
Non-UTF-8 output components, including those inherited from the current directory,
refuse with `recover/out-invalid` before any output directories are created.
File publication never replaces
an occupied name; collisions are reported per-entry with exit 1. A failed run
can leave a partial output, which is retained for inspection. Choose a new path
for a retry. `--verify-only` creates no output and can inspect a checkpoint even
when the supplied output path exists. Both full 64-hex and prefix `--ref`s
verify the chosen record's schema major, content and integrity hashes, and
filename binding (`record/misfiled`), refusing before creating `--out` if the
chosen record is damaged (with no valid copy in another scanned location) or
holds a different checkpoint id. A full 64-hex `--ref` reads its sharded path
directly without scanning other records, falling back to every other real
directory one level under `records/` (including renamed or backup directories
such as `records/4c copy/` or `records/backup/`) and top-level
`records/<id>.json` only after a miss, a damaged direct copy, or a plain
non-directory at its shard; a cryptographically valid record whose filename
matches its id in one of those locations stays recoverable (and is listed as
healthy, exit 0) with a stderr warning naming the locations (printed before any
later recovery error as well). A prefix `--ref` scans candidate names across
every real directory one level under `records/` plus top-level
`records/<64-hex>.json` files (without reading unrelated records), refuses if
any top-level directory cannot be read, is a symlink, or has a non-UTF-8 name,
skips plain non-record entries and malformed `.json` names via bounded
`skipped:` notices, and refuses ambiguous prefixes. Nested subdirectories
deeper than one level are not recursed (matching base), and directories whose
names fail cross-platform path validation (such as colons or trailing dots)
refuse `fs/path-invalid` on record read. `--list` walks the same one-level
directories and top-level `<64-hex>.json` files, skips stray non-record entries
(such as `.DS_Store`, capped to the first few plus a total count) on stderr
without failing, lists healthy checkpoints on stdout, reports any unreadable,
corrupt, unverified, wrong-filename, or non-UTF-8 directory entries on stderr
as damaged, and exits 1 when partial damage is present. Note that `--list`
reports a plain file occupying a 2-hex shard name (such as `records/4c`) or a
malformed `.json` filename inside a directory (such as
`records/4c/<UPPERCASE>.json`) as damaged and exits 1, whereas `--ref` skips
those same entries with a bounded `skipped:` note on stderr so healthy
checkpoints remain recoverable. Check
the receipt and compare the recovered files before relying on them. Keep the
original tree and Git repository: recovery reconstructs checkpoint files, not a
Git repository.
`ws adopt` writes the workspace marker and, for Git trees, attempts to append
its name to the repository's local `info/exclude`, as a line of its own after a
line break. The recipe checks that exact bookkeeping change and requires Git
files to remain unchanged afterwards.

`ckpt init` in a Git repository adds the store to `info/exclude` in the same
way, so `git clean -fd` and `git add -A` leave it alone. `git clean -fdx`
deletes ignored files too, and with them the store and every checkpoint in it
(see [The store and Git](CLI.md#the-store-and-git)).

For a registered tree, `ws status` compares its own workspace save head, so a
completed `ws save` reports `yes` until selected files change. Before its first
save it reports no saved head for this tree, even when the project's head
contains identical files. Pass `--store` explicitly or let status discover it from the valid
marker at the named tree root. Marker, store and registry identity must agree;
damaged or copied markers require registration repair rather than falling back
to the project head. An unmanaged project still compares the current project
head. `ws list --status` uses the same comparison. Keep the checkpoint IDs in
workspace save receipts for recovery.

File content and ordinary file modes are in scope here; empty directories,
directory modes, ACLs and extended attributes are not promised.

Destructive commands are implemented, but this workflow does not use them.
H75 (a late write through an already-dirty mapping evading the Linux
`ws reclaim` deletion check) is closed: the delete now compares each saved
file's content with the rescue on the handle it unlinks, and stops on any
difference. H101, an accepted limitation (only a hostile same-user process
reaches it), concerns replacement of the visible `ckpt-aside-*` name
before a name-based final unlink. Its real CLI reproduction used the separate
reclaim candidate from PR #7; source review also finds the shared primitive in
current Linux restore deletion and replacement and, since H75's fix, in
ordinary `ws reclaim` deletion. It is not a demonstrated current restore or
ordinary reclaim CLI reproduction. H76 additionally records retained writable
file-descriptor/mapping residuals: a program that already holds a file open
can still write between the content comparison and the unlink. A rescue or a successful dry run does not
establish safety against concurrent writers or namespace mutation. See
[the hazard register](HAZARDS.md#the-rescue-before-a-restore) before using
`ws reclaim`, `load`, `take` or `restore-files`.

The agent-box commands are outside this workflow too. The experimental Linux
commands include `ws run` (an agent in a systemd user scope, released when the
scope is gone) and `ws reclaim --stale`, which rescues trees that are idle,
unused and (with `--released-only`)
released, quarantines them for a grace period, and deletes them only if they
still match the rescue. A stale reclaim deletes trees. Its process scan (H107)
and idle rule (H111) are open, its final delete carries the H76/H101 window
(H108), and it needs `--sudo-scan`, where `sudo -n` succeeds, to see into
your own non-dumpable processes. No timer ships to run it. See the
[README](../README.md#agent-boxes-ws-run-ws-release-ws-reclaim---stale) and
[the safety model](HAZARDS.md#agent-box-reclaim-ws-reclaim---stale-the-v1-safety-model).

## Rehearse with an owned scratch tree

Build `ckpt` and `checkpoint-recover` from the same revision as described in
[README.md](../README.md#install), and put both on `PATH` (or set `CKPT` and
`RECOVER` to absolute binary paths). This Bash recipe needs Git and Python 3.
It creates a private scratch project and an agent tree, with committed code,
uncommitted code edits, executable tooling and Git-ignored internal notes.
Nothing is deleted. Keep the printed scratch path until you have reviewed the
receipts and files.

```bash
set -euo pipefail
CKPT=${CKPT:-ckpt}
RECOVER=${RECOVER:-checkpoint-recover}
lab=$(mktemp -d "${TMPDIR:-/tmp}/ckpt-workflow.XXXXXXXX")
project="$lab/project"
agent="$lab/agent-tree"
mkdir "$project" "$agent"
printf 'Rehearsal project\n' > "$project/README.txt"
(cd "$project" && "$CKPT" init --project rehearsal && "$CKPT" save)
store="$project/.checkpoints"

git -C "$agent" init -q
git -C "$agent" config user.name 'Rehearsal'
git -C "$agent" config user.email 'rehearsal@example.invalid'
git -C "$agent" config commit.gpgsign false
git -C "$agent" config core.hooksPath /dev/null
mkdir "$agent/src" "$agent/tools" "$agent/internal"
printf '/internal/\n' > "$agent/.gitignore"
printf '# Rehearsal local excludes\n' > "$agent/.git/info/exclude"
: > "$agent/.ckptignore"
printf 'print("committed baseline")\n' > "$agent/src/app.py"
printf '#!/bin/sh\nexec python3 src/app.py\n' > "$agent/tools/run.sh"
chmod 755 "$agent/tools/run.sh"
git -C "$agent" add .gitignore .ckptignore src tools
git -C "$agent" commit -qm 'Rehearsal baseline'
cp -a "$agent/.git" "$lab/git-before"

printf 'print("draft one")\n' > "$agent/src/app.py"
printf 'Agent plan: first draft\n' > "$agent/internal/agent notes.md"
chmod 640 "$agent/internal/agent notes.md"
python3 -c 'import pathlib,sys; pathlib.Path(sys.argv[1]).write_bytes(bytes(range(256)) * 32)' "$agent/internal/session.bin"
"$CKPT" ws adopt "$agent" --name agent --store "$store"
cp -a "$agent/.git" "$lab/git-after-adopt"
"$CKPT" ws status "$agent" --store "$store"
"$CKPT" ws save agent --store "$store" --json > "$lab/save-one.json"
cp -a "$agent" "$lab/expected-one"

printf 'print("draft two")\n' > "$agent/src/app.py"
printf 'Agent plan: revised after code review\n' > "$agent/internal/agent notes.md"
python3 -c 'import pathlib,sys; pathlib.Path(sys.argv[1]).write_bytes(bytes(reversed(range(256))) * 32)' "$agent/internal/session.bin"
"$CKPT" ws save agent --store "$store" --json > "$lab/save-two.json"
"$CKPT" ws status "$agent" --store "$store"
cp -a "$agent" "$lab/expected-two"

ref_one=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["checkpoint_id"])' "$lab/save-one.json")
ref_two=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["checkpoint_id"])' "$lab/save-two.json")
"$RECOVER" --store "$store" --list
"$RECOVER" --store "$store" --ref "$ref_one" --out "$lab/recovered-one" > "$lab/recovery-one.json"
"$RECOVER" --store "$store" --ref "$ref_two" --out "$lab/recovered-two" > "$lab/recovery-two.json"

python3 - "$lab" <<'PY'
import json, stat, sys
from pathlib import Path
lab = Path(sys.argv[1])
def files(root, excluded=()):
    result = {}
    for path in root.rglob('*'):
        rel = path.relative_to(root)
        if rel.parts[0] in excluded:
            continue
        assert not path.is_symlink(), path
        if path.is_file():
            result[str(rel)] = (stat.S_IMODE(path.stat().st_mode), path.read_bytes())
    return result
saves = [json.loads((lab / f'save-{n}.json').read_text()) for n in ('one', 'two')]
assert saves[0]['checkpoint_id'] != saves[1]['checkpoint_id']
assert all(not save['unchanged'] for save in saves)
for n in ('one', 'two'):
    expected = files(lab / f'expected-{n}', ('.git', '.checkpoint-workspace'))
    recovered = files(lab / f'recovered-{n}')
    assert expected == recovered, f'{n}: paths, bytes or file modes differ'
    receipt = json.loads((lab / f'recovery-{n}.json').read_text())
    assert receipt['corrupt'] == 0 and receipt['bad'] == []
    assert receipt['files'] == len(expected) and receipt['links'] == 0
    assert 'internal/agent notes.md' in recovered
    assert recovered['tools/run.sh'][0] == 0o755
git_before = files(lab / 'git-before')
exclude_mode, exclude_bytes = git_before['info/exclude']
git_before['info/exclude'] = (exclude_mode, exclude_bytes + b'\n.checkpoint-workspace\n')
assert git_before == files(lab / 'git-after-adopt'), 'Unexpected Git change during adoption'
assert files(lab / 'git-after-adopt') == files(lab / 'agent-tree/.git'), 'Git changed after adoption'
assert files(lab / 'expected-two') == files(lab / 'agent-tree'), 'Recovery changed source'
print('Both checkpoints match paths, bytes and file modes; source and Git files preserved after adoption.')
PY
printf 'Review the receipts and recovered trees in %s\n' "$lab"
```

The two recovery receipts must describe complete recovery without bad entries;
a nonzero exit stops the recipe. The comparisons check both historical
versions, the note's mode `0640`, executable mode `0755`, unchanged original
working files, the exact allowed `info/exclude` addition during adoption, and
unchanged `.git` file bytes/modes afterwards. They do not claim recovery
of the excluded Git metadata or certify destructive commands. For real work,
keep checkpoint IDs and rehearse recovery of representative saved files before
reclaiming any disk space.
